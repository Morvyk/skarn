//! Drawing captured frames: the output hook, the dma-buf and shm paths, and finishing a frame
//! once the GPU is done with it.
//!
//! # When
//!
//! An output capture is drawn when the output itself repaints: `render_surface` calls
//! [`Skarn::capture_after_output_render`] once the output's frame is queued, so the capture
//! never delays the flip and sees exactly what that frame shows. Every visual change already
//! asks for a repaint of the outputs it touches, so nothing that changes an output can slip past
//! its captures, and they come at most once per refresh, in step with the screen.
//!
//! A frame the client captures waits for that repaint. It asks for one at once only when it is
//! urgent ([`CaptureHandler::capture_frame_pending`](super::protocol::CaptureHandler)): the
//! session's first frame, or one whose source was repainted while the session had no frame
//! waiting (such a change is new to the session, and the output may have gone idle since). A
//! pending frame is drawn only when its [`ScenePipeline`]'s probe finds something new;
//! otherwise it waits for the next repaint. An idle screen thus costs a capturing client nothing
//! and gets it no frames.
//!
//! A window is captured in the capture pass instead ([`Skarn::capture_windows`]), which runs
//! once per main-loop turn: a window is often not on screen at all (covered, moved off every
//! output, minimized), and then no repaint shows it. What a window shows changes when its client
//! commits, so the compositor's commit handler reports every committing client
//! ([`CaptureState::client_committed`]), as do the few events that change it without a commit
//! (a popup or a surface destroyed, an X11 menu mapped, moved or unmapped), and the pass draws
//! the pending frames of the windows of those clients (and of the windows a pointer drawn into
//! their captures moved over) when the probe finds something new. A commit while a session has no frame waiting makes its next frame
//! urgent, as a repaint does for an output. A session is drawn at most every
//! [`MIN_WINDOW_FRAME_INTERVAL`]; the pass runs again when one it held back is due.
//!
//! The all-outputs source is composed in the capture pass too ([`Skarn::capture_all_outputs`]), from the
//! mirrors of the outputs ([`super::views`]). While a session captures the all-outputs source, every
//! repaint of an output brings its mirror up to date in the output hook, frame pending or not,
//! and the pass draws the pending all-outputs frames when a mirror changed (or the pointer moved,
//! for a session that paints it) and the probe finds something new. A mirror that changed while
//! a session had no frame waiting makes its next frame urgent. A session is drawn at most every
//! [`MIN_ALL_OUTPUTS_FRAME_INTERVAL`]. While an output has no mirror yet, frames wait for it, at
//! most [`MIRROR_WAIT`](super::views::MIRROR_WAIT), and the output is asked to repaint.
//!
//! Thumbnails of outputs and of the all-outputs source are drawn from the same mirrors, so while one
//! exists the outputs it shows keep their mirrors up to date in every repaint as well; the
//! thumbnails themselves are drawn in the capture pass ([`super::views`]).
//!
//! The pointer's images, the frames of cursor sessions' capture sessions, are drawn in the
//! capture pass too ([`Skarn::capture_cursors`]), right after the cursor sessions were told
//! where the pointer is: a pending frame is drawn once the pointer is over its source and shows
//! an image the session has not got yet, which the pass tells from a key of the image rather
//! than by building it ([`super::cursor::CursorKey`]). A client cursor surface changes with its
//! commits, which wake the loop; an animated cursor with its steps, for which the pass wakes the
//! loop itself.
//!
//! The display sends a covered or off-screen window its frame callbacks once a second at most,
//! or never, and most clients only draw when they have one: its stream would stall. Once a frame
//! of such a window is ready, the window gets its callbacks from the capture
//! ([`Skarn::capture_frame_callbacks`]), so the capturing client's pace drives it. It also gets
//! them when the pass finds nothing new for a pending frame of it: a client may commit only to
//! ask for its next callback (Firefox does whenever it has nothing new to draw), and would never
//! draw again without it. Those come at most once per refresh of the output they are sent for,
//! so a client asking again at once does not keep the pass busy. A window on a hidden workspace
//! gets them too, for its workspace's output: it is not suspended while it is captured
//! (01 §3.14). A minimized window gets none: it is suspended, and its stream shows its last
//! frame until it is restored.
//!
//! # How
//!
//! The source's scene is built once per repaint or pass, in SDR ([`scene`]), and every
//! pending frame is drawn from it:
//!
//! An output's scene has the backdrops of its blurred windows and layer surfaces, as the display's
//! list has (contract §5.7). Their pictures are kept by a [`BlurContext`] per output
//! ([`OutputBlur`]), which every session of the output and its mirror share because they share the
//! scene: the hook tracks the scene before any probe, so the probes see what changed behind the
//! backdrops, and runs the context's jobs only once something is going to be drawn (a probe that
//! found new content, or a mirror that is brought up to date). An idle output costs no job. The
//! context ends with the last thing that needed it ([`CaptureState::prune_blurs`]).
//!
//! * a **dma-buf** is rendered into directly (`Bind<Dmabuf>`; the renderer keeps the import
//!   cached for as long as the dma-buf lives), with whatever that buffer missed redrawn;
//! * an **shm** buffer gets its frame through a staging texture of the session, which always
//!   holds the session's last frame: the frame is drawn there, and only the part of it the
//!   buffer lacks is read back ([`VulkanRenderer::copy_texture_async`]) and copied in.
//!
//! # Completion
//!
//! NVIDIA has no implicit synchronisation of dma-bufs, and the protocol carries no fences: a
//! frame may only be `ready` once the GPU has finished it. The render's (or readback's)
//! `sync_file` goes into the event loop, and [`Skarn::capture_gpu_done`] finishes the frame when
//! it is readable: it copies an shm frame into its buffer (unless the frame failed or its client
//! destroyed it meanwhile), then sends `ready` with the probe's damage and the time the output's
//! frame is shown (for a window, the time it was drawn). Until
//! then the frame keeps its target and the scene it was drawn from: the scene's elements hold the
//! client buffers, whose explicit-sync release points must not fire while the GPU still reads
//! them. A mirror's render delivers no frame, but reads the same buffers: its scene is kept until
//! its own `sync_file` is readable ([`Skarn::capture_keep`]).
//!
//! Whatever fails after the probe found something (a dma-buf the driver refuses: the frame fails
//! with `buffer_constraints`; a failed render, readback or copy: `unknown`) drops the session's
//! pipeline, so its next frame is drawn and reported whole, and makes that frame urgent. So does
//! a frame the client destroys while the GPU draws it: the probe took its changes as delivered.

use std::{
    cell::RefCell,
    collections::HashSet,
    fmt,
    os::fd::OwnedFd,
    rc::Rc,
    time::{Duration, Instant},
};

use smithay::{
    backend::{
        allocator::{dmabuf::Dmabuf, Fourcc},
        drm::DrmNode,
        renderer::{sync::SyncPoint, Bind, Color32F, ExportMem, Offscreen, Texture},
    },
    desktop::{utils::surface_primary_scanout_output, Window},
    input::pointer::CursorImageStatus,
    output::Output,
    reexports::{
        calloop::{
            generic::Generic,
            timer::{TimeoutAction, Timer},
            Interest, Mode, PostAction, RegistrationToken,
        },
        drm::control::crtc,
        wayland_protocols::ext::image_copy_capture::v1::server::ext_image_copy_capture_frame_v1::FailureReason,
        wayland_server::{
            backend::ClientId,
            protocol::{wl_buffer::WlBuffer, wl_shm},
            Resource,
        },
    },
    utils::{Buffer, IsAlive, Logical, Physical, Point, Rectangle, Scale, Size, Transform},
    wayland::{
        compositor::with_states,
        seat::WaylandFocus,
        shm::{with_buffer_contents_mut, BufferData},
    },
};
use rustix::event::{poll, PollFd, PollFlags};
use tracing::{debug, trace, warn};

use super::{
    cursor::{CursorKey, PointerImage},
    geometry::SourceGeometry,
    pipeline::{PaintElement, ScenePipeline},
    scene::{self, CaptureBlur, CapturePointer, CaptureScene},
    session::{CaptureBuffer, CursorSessionId, FrameId, PendingFrame, SessionId, SessionKind, Shape},
    source::CaptureSource,
    toplevels::ToplevelId,
    views::{SceneView, MIRROR_WAIT},
    CaptureState, WindowPlace,
};
use crate::{
    color::OutputColorState,
    effects::context::BlurContext,
    render::{PendingReadback, VulkanError, VulkanRenderer, VulkanTexture, VulkanTextureMapping},
    state::Skarn,
};

/// How often a session on a window is drawn at most. Consumers pace themselves (the portal asks
/// for frames at its stream's rate), so this only bounds what a client asking for frames in a
/// busy loop costs.
pub const MIN_WINDOW_FRAME_INTERVAL: Duration = Duration::from_millis(4);

/// How often a session on the all-outputs source is drawn at most. The mirrors change at most once per
/// refresh of their outputs, but the pointer a session paints moves with every input event, and
/// an all-outputs frame is the largest capture there is.
pub const MIN_ALL_OUTPUTS_FRAME_INTERVAL: Duration = Duration::from_millis(4);

/// Identifies a capture the GPU is drawing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct InFlightId(u64);

/// What the renderer keeps for a session between its frames.
#[derive(Debug)]
pub struct SessionRender {
    pipeline: ScenePipeline,
    /// Where frames for shm buffers are drawn before they are read back.
    staging: Option<Staging>,
    /// When a frame was last submitted (window and all-outputs sessions, for
    /// [`MIN_WINDOW_FRAME_INTERVAL`] and [`MIN_ALL_OUTPUTS_FRAME_INTERVAL`]).
    drawn: Option<Instant>,
    /// The pointer image the session's last drawn frame showed, or that its probe found the
    /// session had already (the capture sessions of cursor sessions).
    shown: Option<CursorKey>,
}

impl SessionRender {
    pub(super) fn new(size: Size<i32, Physical>, scale: Scale<f64>) -> Self {
        SessionRender {
            pipeline: ScenePipeline::new(size, scale),
            staging: None,
            drawn: None,
            shown: None,
        }
    }

    /// The session's next frame is drawn and delivered whole, even if its source shows what
    /// the last one did. The staging texture stays: a client that asks for whole frames one
    /// after the other (wlr-screencopy's `copy`) would have it made anew for each.
    pub(super) fn restart(&mut self) {
        self.pipeline.restart();
        self.drawn = None;
    }
}

/// The blur of an output's captures: the backdrops' pictures of the scene its sessions and its
/// mirror draw. Dropped with the last of them ([`CaptureState::prune_blurs`]), which gives the images
/// back to the renderer.
#[derive(Default)]
pub struct OutputBlur(pub(super) BlurContext);

impl fmt::Debug for OutputBlur {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OutputBlur")
            .field("backdrops", &self.0.backdrops())
            .field("bytes", &self.0.allocated_bytes())
            .finish()
    }
}

/// The blur of one pass over an output's scene: the output's context, out of the capture state for
/// the pass, and whether its jobs ran yet.
struct PassBlur {
    context: BlurContext,
    now: Instant,
    /// The jobs ran: they run once per scene, for whichever draw comes first.
    executed: bool,
    /// Jobs the budget left for the next turn: the output owes a repaint.
    deferred: usize,
}

impl PassBlur {
    fn new(context: BlurContext) -> Self {
        PassBlur {
            context,
            now: Instant::now(),
            executed: false,
            deferred: 0,
        }
    }

    /// Runs the jobs `scene`'s backdrops need, unless they ran already in this pass. Called when
    /// something is about to be drawn from the scene, and not before.
    fn execute(&mut self, renderer: &mut VulkanRenderer, scene: &CaptureScene) {
        if !self.executed {
            self.executed = true;
            self.deferred = scene.execute(&mut self.context, renderer, self.now).deferred;
        }
    }
}

/// A session's staging texture for shm buffers.
#[derive(Debug)]
struct Staging {
    texture: VulkanTexture,
    fourcc: Fourcc,
    /// The texture holds the painter's last frame; not so when it is new, or when the last
    /// frame went into a dma-buf.
    current: bool,
}

/// A capture the GPU is drawing.
#[derive(Debug)]
pub struct InFlight {
    frame: FrameId,
    session: SessionId,
    /// The device that draws it.
    node: DrmNode,
    /// What changed since the session's last frame.
    damage: Vec<Rectangle<i32, Buffer>>,
    /// When the content is shown (`CLOCK_MONOTONIC`).
    presented: Duration,
    target: Target,
    /// The scene it was drawn from. Its elements hold the client buffers it samples, which are
    /// released (and their release points signalled) only when the GPU is done.
    _scene: Rc<CaptureScene>,
    /// The window captured and its identifier, as the window may need its frame callbacks from
    /// the capture once the frame is ready ([`Skarn::capture_frame_callbacks`]); `None` for
    /// outputs and minimized windows.
    window: Option<(ToplevelId, Window)>,
}

/// Where a capture is drawn.
#[derive(Debug)]
enum Target {
    /// Straight into the client's dma-buf, held until the GPU is done with it.
    Dmabuf { _dmabuf: Dmabuf },
    /// Into the staging texture, then a part of it read back into `readback`, to be copied
    /// into `region` of the client's shm `buffer`. A frame with a [`Shape`] that turns it has
    /// its pixels turned on the way: `turn` is the size they were read back at, and the
    /// transform.
    Shm {
        buffer: WlBuffer,
        region: Rectangle<i32, Buffer>,
        readback: VulkanTextureMapping,
        turn: Option<(Size<i32, Buffer>, Transform)>,
    },
}

/// Why a frame could not be drawn.
enum Failure {
    /// The client's dma-buf cannot be rendered into (a layout the driver refuses).
    Bind(VulkanError),
    /// A frame with a [`Shape`] came with a dma-buf, which such frames are not offered.
    Shaped,
    /// Anything else.
    Render(VulkanError),
}

/// What the pending frames of one source are drawn from: an output repaint's scene, or a
/// window's or the all-outputs source's in the capture pass.
struct CapturePass {
    node: DrmNode,
    scene: Rc<CaptureScene>,
    /// The buffer size.
    size: Size<i32, Physical>,
    /// The scale the scene's elements were built at.
    scale: Scale<f64>,
    /// When the content is shown: the repainted frame's presentation, or when a window was drawn.
    presented: Duration,
    /// The window captured, for its frame callbacks ([`InFlight::window`]).
    window: Option<(ToplevelId, Window)>,
    /// The blur of the scene's backdrops, for an output's scene that has tracked them.
    blur: Option<RefCell<PassBlur>>,
}

/// When the frames of window captures are drawn ([`Skarn::capture_windows`]).
#[derive(Debug, Default)]
pub struct WindowSchedule {
    /// Whether some session captures a window: commits are only recorded then.
    watching: bool,
    /// The clients that committed a surface since the last pass.
    committed: HashSet<ClientId>,
    /// Window sessions whose pending frame the next pass draws if it shows something new, even
    /// though nothing reported a change: urgent frames, and frames the rate limit held back.
    due: HashSet<SessionId>,
    /// Where the pointer was and what it showed at the last pass, while a window session paints
    /// it.
    pointer: Option<(Point<f64, Logical>, CursorImageStatus)>,
    /// The timer that runs the capture pass at the instant it holds, unless something else does
    /// first.
    wake: Option<(Instant, RegistrationToken)>,
}

impl WindowSchedule {
    /// `client` committed a surface: the windows of that client may show something new.
    pub fn client_committed(&mut self, client: &ClientId) {
        if self.watching {
            self.committed.insert(client.clone());
        }
    }

    /// A frame of the window session `session` became pending: an urgent one is drawn by the
    /// next pass, the others wait until the window changes.
    pub fn frame_pending(&mut self, session: SessionId, urgent: bool) {
        self.watching = true;
        if urgent {
            self.due.insert(session);
        }
    }
}

/// When the frames of all-outputs captures are drawn ([`Skarn::capture_all_outputs`]).
#[derive(Debug, Default)]
pub struct AllOutputsSchedule {
    /// All-outputs sessions whose pending frame the next pass draws if it shows something new, even
    /// though no mirror changed: urgent frames, and frames the rate limit or the wait for the
    /// mirrors held back.
    due: HashSet<SessionId>,
    /// Where the pointer was and what it showed at the last pass, while an all-outputs session
    /// paints it.
    pointer: Option<(Point<f64, Logical>, CursorImageStatus)>,
    /// Until when frames wait for the mirrors of outputs that have none yet; kept once passed
    /// until every output has one, so that an output that cannot repaint is waited for once.
    mirror_wait: Option<Instant>,
}

impl AllOutputsSchedule {
    /// A frame of the all-outputs session `session` became pending: an urgent one is drawn by the
    /// next pass, the others wait until a mirror changes.
    pub fn frame_pending(&mut self, session: SessionId, urgent: bool) {
        if urgent {
            self.due.insert(session);
        }
    }
}

impl Skarn {
    /// The output hook: `render_surface` calls it for the output of `node`/`crtc` once the
    /// output's frame is queued (or failed to be, unless the session is inactive). Draws the
    /// pending frames of the sessions capturing that output that have something new to show;
    /// their content is the frame shown at `frame_target`. While a session captures all
    /// outputs or a thumbnail is drawn from the output's mirror, it also brings the mirror up
    /// to date, whether a frame is pending or not: an output that goes idle afterwards would
    /// otherwise leave its mirror stale.
    pub fn capture_after_output_render(&mut self, node: DrmNode, crtc: crtc::Handle, frame_target: Duration) {
        let Some(output) = self
            .backend
            .devices
            .get(&node)
            .and_then(|device| device.surfaces.get(&crtc))
            .map(|surface| surface.output.clone())
        else {
            return;
        };
        // Every output is composed on the primary GPU, whatever GPU shows it
        // ([`crate::backend::transfer`]): its captures are drawn there, and so are the
        // all-outputs source and the thumbnails.
        let node = self.backend.primary_node;
        let mirror = self.capture.is_capturing(&CaptureSource::AllOutputs)
            || self.capture.thumbnails.needs_mirror(&output.downgrade());
        let mut frames: Vec<PendingFrame> = Vec::new();
        for session in self.capture.output_sessions(&output) {
            match self.capture.pending_frame(session) {
                Some(frame) => frames.push(frame),
                // What this repaint changed is new to the session's next frame, which may be
                // captured once the output has gone idle: that one must not wait for a change.
                None => self.capture.mark_stale(session),
            }
        }
        if frames.is_empty() && !mirror {
            return;
        }
        let (Some(geometry), Some(area)) = (
            self.capture_geometry(&CaptureSource::Output(output.downgrade())),
            self.space.output_geometry(&output),
        ) else {
            return;
        };
        // A frame captured under constraints the output no longer has (a new mode) waits for
        // the capture pass, which sends the new ones and fails it. The frame the client captures
        // into its new buffers must not wait for the output to change again.
        let size = geometry.buffer_size();
        let (frames, outdated): (Vec<PendingFrame>, Vec<PendingFrame>) = frames.into_iter().partition(|frame| {
            let constraints = self.capture.session(frame.session).and_then(|session| session.constraints.as_ref());
            constraints.is_some_and(|constraints| constraints.size == size)
        });
        for frame in outdated {
            self.capture.mark_stale(frame.session);
        }
        // An export frame keeps the constraints it was made with: one made before the output
        // changed its size has a buffer of the old one, and fails. (The frames of ext sessions
        // always fit: new constraints failed those that did not.)
        let (frames, misfits): (Vec<PendingFrame>, Vec<PendingFrame>) =
            frames.into_iter().partition(|frame| frame.fits(size));
        for frame in misfits {
            self.capture.mark_stale(frame.session);
            self.capture.frame_failed(frame.frame, FailureReason::BufferConstraints);
        }
        if frames.is_empty() && !mirror {
            return;
        }

        let pointer = CapturePointer {
            cursor: &self.backend.cursor,
            status: &self.cursor_status,
            location: self.pointer.current_location(),
            dnd_icon: self.dnd_icon.as_ref(),
            now: self.clock.now().into(),
        };
        let Some(device) = self.backend.devices.get_mut(&node) else {
            return;
        };
        let renderer = &mut device.renderer;
        // Captures are sRGB SDR whatever the output shows; the output's next frame sets its
        // own state again, but nothing else should find the renderer changed behind its back.
        let display_color = renderer.output_color();
        renderer.set_output_color(OutputColorState::SDR);
        // The scene shows the blur as the display does, from a context of the capture's own
        // (contract §5.7); it is given back when the pass is over, or dropped with `[blur]` off.
        let blurring = self.effects.blur().enabled && renderer.blur_supported();
        let taken = self.capture.blurs.remove(&output.downgrade());
        let mut blur = blurring.then(|| PassBlur::new(taken.unwrap_or_default().0));
        let scene = scene::output_scene(
            renderer,
            &output,
            area,
            &self.space,
            &mut self.decorations,
            &pointer,
            geometry.scale,
            None,
            self.panel.scene(pointer.now, true).as_mut(),
            blur.as_mut().map(|blur| CaptureBlur {
                context: &mut blur.context,
                config: self.effects.blur(),
            }),
            // What a client captures: the windows marked "no screen cast" are black.
            true,
        );
        // Before any probe: they see the backdrops' damage.
        if let Some(blur) = blur.as_mut() {
            scene.track(&mut blur.context, blur.now);
        }
        let mut pass = CapturePass {
            node,
            scene: Rc::new(scene),
            size: geometry.size,
            scale: geometry.scale,
            presented: frame_target,
            window: None,
            blur: blur.map(RefCell::new),
        };
        let submitted: Vec<(InFlightId, Option<OwnedFd>)> = frames
            .into_iter()
            .filter_map(|frame| draw_frame(&mut self.capture, renderer, &pass, frame))
            .collect();
        // The mirror is what the output shows, without the pointer: the all-outputs source and the
        // thumbnails draw that themselves, over every output.
        let mut mirrored = None;
        if mirror {
            // Its update draws what changed, which is where the backdrops' jobs are needed.
            if let Some(blur) = &pass.blur {
                blur.borrow_mut().execute(renderer, &pass.scene);
            }
            let elements = pass.scene.elements(false);
            let clear = pass.scene.clear();
            match self.capture.mirrors.update(renderer, &output, geometry.size, geometry.scale, &elements, clear) {
                Ok(Some(sync)) => {
                    mirrored = Some(fence_fd(&sync));
                    self.capture.thumbnails.mirror_changed(&output);
                }
                Ok(None) => {}
                Err(err) => warn!(output = output.name(), "cannot mirror the output: {err}"),
            }
        }
        renderer.set_output_color(display_color);
        let deferred = match pass.blur.take() {
            Some(blur) => {
                let blur = blur.into_inner();
                self.capture.blurs.insert(output.downgrade(), OutputBlur(blur.context));
                blur.deferred
            }
            None => 0,
        };
        for (id, fence) in submitted {
            self.capture_watch(id, fence);
        }
        if let Some(fence) = mirrored {
            self.capture_keep(fence, &pass.scene);
        }
        if deferred > 0 {
            // The budget left backdrops a frame behind: the output repaints, and the next scene
            // draws them.
            self.schedule_repaint_output(&output);
        }
    }

    /// Keeps `scene` until `fence` is readable (at once without a fence: the GPU is done
    /// already). A render that delivers no frame, a mirror's or a thumbnail's, still reads the
    /// client buffers the scene's elements hold, whose explicit-sync release points must not
    /// fire before the GPU is done with them. The event loop holds the scene: the source that
    /// watches the fence owns it and drops it once the fence is readable, which wakes the loop.
    pub(crate) fn capture_keep(&mut self, fence: Option<OwnedFd>, scene: &Rc<CaptureScene>) {
        let Some(fence) = fence else {
            return;
        };
        let kept = scene.clone();
        let source = Generic::new(fence, Interest::READ, Mode::OneShot);
        let inserted = self.handle.insert_source(source, move |_, _, _| {
            // Released when the source is removed, which drops this callback.
            let _ = &kept;
            Ok(PostAction::Remove)
        });
        if let Err(err) = inserted {
            // The buffers must stay until the GPU is done: wait here instead.
            warn!("cannot watch the fence of a mirror or thumbnail, waiting for it: {}", err.error);
            let fence = err.inserted.unwrap();
            let mut fds = [PollFd::new(&fence, PollFlags::IN)];
            if let Err(err) = poll(&mut fds, None) {
                warn!("waiting for the fence of a mirror or thumbnail failed: {err}");
            }
        }
    }

    /// Finishes capture `id` ([`Skarn::capture_gpu_done`]) once `fence` is readable, from the
    /// event loop, so the compositor never waits on the GPU; at once without a fence (the GPU
    /// is done already). Not through an idle callback: this may run in one, and calloop would
    /// then only run the new one after the next event, however long that takes on an idle
    /// screen.
    fn capture_watch(&mut self, id: InFlightId, fence: Option<OwnedFd>) {
        if let Some(fence) = fence {
            let source = Generic::new(fence, Interest::READ, Mode::OneShot);
            let inserted = self.handle.insert_source(source, move |_, _, state| {
                state.capture_gpu_done(id);
                Ok(PostAction::Remove)
            });
            let Err(err) = inserted else {
                return;
            };
            // `ready` must never come before the GPU is done: wait here instead.
            warn!("cannot watch a capture fence, waiting for it: {}", err.error);
            let fence = err.inserted.unwrap();
            let mut fds = [PollFd::new(&fence, PollFlags::IN)];
            if let Err(err) = poll(&mut fds, None) {
                warn!("waiting for a capture fence failed: {err}");
            }
        }
        self.capture_gpu_done(id);
    }

    /// The GPU finished capture `id`: an shm frame is copied into its buffer, and the frame is
    /// `ready`, or fails when that did not work. Dropping the entry releases what it held.
    ///
    /// A frame that is no longer delivered is not copied: one that failed meanwhile (its session
    /// stopped because its output went away or its client lost access) or that its client
    /// destroyed. The client may have reused its buffer already, and no damage tracking counts
    /// the buffer as holding the frame: a stopped session has none, and a destroyed frame took
    /// its session's with it (`CaptureState::remove_frame`).
    fn capture_gpu_done(&mut self, id: InFlightId) {
        let Some(entry) = self.capture.in_flight.remove(&id) else {
            return;
        };
        let delivered = self.capture.delivers(entry.frame);
        let copied = match &entry.target {
            Target::Shm {
                buffer,
                region,
                readback,
                turn,
            } if delivered => match self.backend.devices.get_mut(&entry.node) {
                Some(device) => copy_into_shm(&mut device.renderer, readback, buffer, *region, *turn),
                None => Err("the GPU is gone".to_owned()),
            },
            _ => Ok(()),
        };
        match copied {
            Ok(()) => {
                trace!(session = entry.session.0, delivered, "capture frame done");
                // Carries the damage of a destroyed frame over and forgets it; nothing for one
                // that failed.
                self.capture.frame_ready(entry.frame, &entry.damage, entry.presented);
                if let Some((identifier, window)) = entry.window.as_ref().filter(|_| delivered) {
                    self.capture_frame_callbacks(identifier, window);
                }
            }
            Err(err) => {
                debug!(session = entry.session.0, "capture into an shm buffer failed: {err}");
                // The buffer does not hold what the session's history says it does.
                self.capture.renders.remove(&entry.session);
                self.capture.mark_stale(entry.session);
                self.capture.frame_failed(entry.frame, FailureReason::Unknown);
            }
        }
    }

    /// The window half of the capture pass (see the module documentation): draws the pending
    /// frames of window sessions whose window may show something new, and makes the next frame
    /// of the others urgent when their window changed while they had none waiting.
    ///
    /// A pending frame is looked at when its window's client committed since the last pass, when
    /// the pointer moved or changed for a session that paints it, when it is urgent or was held
    /// back, and when the session's damage tracking does not fit the window any more (a new
    /// size or scale, or the letterboxing of a resize); the probe then decides whether there is
    /// anything to draw.
    pub(super) fn capture_windows(&mut self) {
        let sessions: Vec<(SessionId, ToplevelId, bool)> = self
            .capture
            .sessions()
            .filter(|session| session.is_live())
            .filter_map(|session| match (&session.source, session.kind) {
                (CaptureSource::Toplevel(identifier), SessionKind::Image { paint_cursors }) => {
                    Some((session.id, identifier.clone(), paint_cursors))
                }
                _ => None,
            })
            .collect();
        let schedule = &mut self.capture.schedule;
        schedule.watching = !sessions.is_empty();
        if sessions.is_empty() {
            schedule.committed.clear();
            schedule.due.clear();
            schedule.pointer = None;
            return;
        }
        // Nothing is drawn while the session is paused (another VT has the GPU); what changed
        // meanwhile is still recorded when it becomes active again.
        if !self.backend.is_active() {
            return;
        }
        schedule.due.retain(|due| sessions.iter().any(|(session, ..)| session == due));
        let committed = std::mem::take(&mut schedule.committed);
        // Where the pointer is and what it shows, and what it was at the last pass, while a
        // session paints it.
        let paints = sessions.iter().any(|(_, _, paint_cursors)| *paint_cursors);
        let pointer = paints.then(|| (self.pointer.current_location(), self.cursor_status.clone()));
        let last_pointer = std::mem::replace(&mut schedule.pointer, pointer.clone());
        let pointer_changed = pointer != last_pointer;

        let now = Instant::now();
        let mut frames: Vec<WindowFrame> = Vec::new();
        for (session, identifier, paint_cursors) in sessions {
            let Some(place) = self.window_place(&identifier) else {
                continue;
            };
            let client = place.window.wl_surface().and_then(|surface| surface.client());
            // The pointer only shows over the window (never over one off screen, minimized or
            // on a hidden workspace): a change matters where it is or was over it.
            let over = |pointer: &Option<(Point<f64, Logical>, CursorImageStatus)>| {
                pointer
                    .as_ref()
                    .is_some_and(|(location, _)| place.area.to_f64().contains(*location))
            };
            let pointer_changed =
                paint_cursors && pointer_changed && place.on_screen() && (over(&pointer) || over(&last_pointer));
            let changed = client.is_some_and(|client| committed.contains(&client.id())) || pointer_changed;
            let Some(frame) = self.capture.pending_frame(session) else {
                // What changed is new to the session's next frame, which must not wait for the
                // window to change once more.
                if changed {
                    self.capture.mark_stale(session);
                }
                continue;
            };
            let Some(geometry) = self.window_frame_geometry(session, &identifier) else {
                continue;
            };
            let render = self.capture.renders.get(&session);
            let fits = render.is_some_and(|render| render.pipeline.fits(geometry.size, geometry.content_scale()));
            if !changed && fits && !self.capture.schedule.due.contains(&session) {
                continue;
            }
            let next = render
                .and_then(|render| render.drawn)
                .map(|drawn| drawn + MIN_WINDOW_FRAME_INTERVAL)
                .filter(|next| *next > now);
            if let Some(next) = next {
                self.capture.schedule.due.insert(session);
                self.capture_wake_at(next);
                continue;
            }
            self.capture.schedule.due.remove(&session);
            let companions = if place.on_screen() {
                scene::companions(&self.space, &place.window, place.area)
            } else {
                Vec::new()
            };
            frames.push(WindowFrame {
                frame,
                identifier,
                place,
                geometry,
                companions,
            });
        }
        if !frames.is_empty() {
            self.draw_window_frames(frames, now);
        }
    }

    /// How the pending frame of `session`, a session on the window `identifier`, is drawn: the
    /// window as it is now, letterboxed into the session's buffers while its sessions do not
    /// have its size yet. An export frame has the buffer size it was given when it was made,
    /// which new constraints do not change (they fail no export frame).
    fn window_frame_geometry(&self, session: SessionId, identifier: &ToplevelId) -> Option<SourceGeometry> {
        let geometry = self.capture_geometry(&CaptureSource::Toplevel(identifier.clone()))?;
        let entry = self.capture.session(session)?;
        let size = if entry.is_export() {
            self.capture.pending_frame(session)?.size
        } else {
            entry.constraints.as_ref()?.size
        };
        Some(geometry.letterboxed((size.w, size.h).into()))
    }

    /// Draws `frames` (pending frames of window sessions that may show something new) on the
    /// primary GPU, each window's scene built once for its sessions, at `now`.
    fn draw_window_frames(&mut self, frames: Vec<WindowFrame>, now: Instant) {
        let node = self.backend.primary_node;
        let presented: Duration = self.clock.now().into();
        let pointer = CapturePointer {
            cursor: &self.backend.cursor,
            status: &self.cursor_status,
            location: self.pointer.current_location(),
            // A dragged icon belongs to the screen, not to the window under it.
            dnd_icon: None,
            now: presented,
        };
        let Some(device) = self.backend.devices.get_mut(&node) else {
            return;
        };
        let renderer = &mut device.renderer;
        // Captures are sRGB SDR whatever an output shows; the next output render sets its own
        // state again, but nothing else should find the renderer changed behind its back.
        let display_color = renderer.output_color();
        renderer.set_output_color(OutputColorState::SDR);
        let mut scenes: Vec<(Window, SourceGeometry, Rc<CaptureScene>)> = Vec::new();
        let mut submitted: Vec<(InFlightId, Option<OwnedFd>)> = Vec::new();
        // Sessions on windows that are not minimized whose pending frame found nothing new.
        let mut idle: Vec<(SessionId, ToplevelId, Window)> = Vec::new();
        for WindowFrame {
            frame,
            identifier,
            place,
            geometry,
            companions,
        } in frames
        {
            let built = scenes
                .iter()
                .find(|(window, built, _)| *window == place.window && *built == geometry)
                .map(|(_, _, scene)| scene.clone());
            let scene = built.unwrap_or_else(|| {
                let pointer = place.on_screen().then_some(&pointer);
                let scene = if crate::window::shielded(&place.window) {
                    scene::shielded_window_scene()
                } else {
                    scene::window_scene(renderer, &place.window, place.area, &companions, &geometry, pointer)
                };
                let scene = Rc::new(scene);
                scenes.push((place.window.clone(), geometry, scene.clone()));
                scene
            });
            let pass = CapturePass {
                node,
                scene,
                size: geometry.size,
                scale: geometry.content_scale(),
                presented,
                // A minimized window is suspended: it freezes on its last frame. A hidden one is
                // not while it is captured, and draws at the capture's pace.
                window: (!place.minimized).then_some((identifier, place.window)),
                // A window's scene is the client's raw pixels: no backdrops.
                blur: None,
            };
            let (session, pending) = (frame.session, frame.frame);
            match draw_frame(&mut self.capture, renderer, &pass, frame) {
                Some(capture) => {
                    if let Some(render) = self.capture.renders.get_mut(&session) {
                        render.drawn = Some(now);
                    }
                    submitted.push(capture);
                }
                // Nothing new (the frame did not fail): it waits for the window to change.
                None if self.capture.pending_frame(session).is_some_and(|frame| frame.frame == pending) => {
                    if let Some((identifier, window)) = pass.window {
                        idle.push((session, identifier, window));
                    }
                }
                None => {}
            }
        }
        renderer.set_output_color(display_color);
        for (id, fence) in submitted {
            self.capture_watch(id, fence);
        }
        for (session, identifier, window) in idle {
            self.capture_idle_callbacks(session, &identifier, &window, now);
        }
    }

    /// The all-outputs source half of the capture pass (see the module documentation): draws the pending
    /// frames of all-outputs sessions when a mirror changed, the pointer moved or changed for a
    /// session that paints it, the frame is urgent or was held back, or the session's damage
    /// tracking does not fit the all-outputs source any more; the probe then decides whether there is
    /// anything to draw. Drops the mirrors with the last all-outputs session, but for those
    /// thumbnails are drawn from.
    pub(super) fn capture_all_outputs(&mut self) {
        let sessions: Vec<(SessionId, bool)> = self
            .capture
            .sessions()
            .filter(|session| session.is_live())
            .filter_map(|session| match (&session.source, session.kind) {
                (CaptureSource::AllOutputs, SessionKind::Image { paint_cursors }) => Some((session.id, paint_cursors)),
                _ => None,
            })
            .collect();
        if sessions.is_empty() {
            if !self.capture.mirrors.is_empty() {
                let thumbnails = &self.capture.thumbnails;
                self.capture
                    .mirrors
                    .retain_where(|output| thumbnails.needs_mirror(output));
            }
            self.capture.all_outputs = AllOutputsSchedule::default();
            return;
        }
        // Nothing is drawn while the session is paused (another VT has the GPU); the outputs
        // repaint, and so bring their mirrors up to date, when it becomes active again.
        if !self.backend.is_active() {
            return;
        }
        let outputs: Vec<Output> = self.space.outputs().cloned().collect();
        self.capture.mirrors.retain(&outputs);
        let mirrors_changed = self.capture.mirrors.take_changed();
        let schedule = &mut self.capture.all_outputs;
        schedule.due.retain(|due| sessions.iter().any(|(session, _)| session == due));
        let paints = sessions.iter().any(|(_, paint_cursors)| *paint_cursors);
        let pointer = paints.then(|| (self.pointer.current_location(), self.cursor_status.clone()));
        let pointer_changed = std::mem::replace(&mut schedule.pointer, pointer.clone()) != pointer;

        let now = Instant::now();
        let waiting = self.wait_for_mirrors(&outputs, now);
        let Some(geometry) = self.capture_geometry(&CaptureSource::AllOutputs) else {
            return;
        };
        let mut frames: Vec<PendingFrame> = Vec::new();
        for (session, paint_cursors) in sessions {
            let changed = mirrors_changed || (paint_cursors && pointer_changed);
            let Some(frame) = self.capture.pending_frame(session) else {
                // What changed is new to the session's next frame, which must not wait for the
                // all-outputs source to change once more.
                if changed {
                    self.capture.mark_stale(session);
                }
                continue;
            };
            // The constraints were brought up to date earlier in this pass, which failed a
            // pending frame whose buffer no longer fits.
            let constraints = self.capture.session(session).and_then(|session| session.constraints.as_ref());
            if !constraints.is_some_and(|constraints| constraints.size == geometry.buffer_size()) {
                continue;
            }
            let render = self.capture.renders.get(&session);
            let fits = render.is_some_and(|render| render.pipeline.fits(geometry.size, geometry.scale));
            if !changed && fits && !self.capture.all_outputs.due.contains(&session) {
                continue;
            }
            if waiting {
                // The pass runs again when the mirrors come or the wait is over.
                self.capture.all_outputs.due.insert(session);
                continue;
            }
            let next = render
                .and_then(|render| render.drawn)
                .map(|drawn| drawn + MIN_ALL_OUTPUTS_FRAME_INTERVAL)
                .filter(|next| *next > now);
            if let Some(next) = next {
                self.capture.all_outputs.due.insert(session);
                self.capture_wake_at(next);
                continue;
            }
            self.capture.all_outputs.due.remove(&session);
            frames.push(frame);
        }
        if !frames.is_empty() {
            self.draw_all_outputs_frames(frames, &outputs, geometry, now);
        }
    }

    /// Whether all-outputs frames wait for the mirrors of `outputs` at `now`: while an output has
    /// no mirror yet, for [`MIRROR_WAIT`] at most since this found it missing. The outputs
    /// without one are asked to repaint then, which makes their mirrors, and the pass runs again
    /// when the wait is over; an output still without a mirror by then is black in the frames.
    fn wait_for_mirrors(&mut self, outputs: &[Output], now: Instant) -> bool {
        let missing: Vec<&Output> = outputs
            .iter()
            .filter(|output| self.capture.mirrors.get(output).is_none())
            .collect();
        if missing.is_empty() {
            self.capture.all_outputs.mirror_wait = None;
            return false;
        }
        if let Some(deadline) = self.capture.all_outputs.mirror_wait {
            return now < deadline;
        }
        let deadline = now + MIRROR_WAIT;
        self.capture.all_outputs.mirror_wait = Some(deadline);
        for output in missing {
            self.schedule_repaint_output(output);
        }
        self.capture_wake_at(deadline);
        true
    }

    /// Draws `frames` (pending frames of all-outputs sessions) on the primary GPU from one scene
    /// of the mirrors of `outputs`, as `geometry` places them, at `now`.
    fn draw_all_outputs_frames(
        &mut self,
        frames: Vec<PendingFrame>,
        outputs: &[Output],
        geometry: SourceGeometry,
        now: Instant,
    ) {
        let node = self.backend.primary_node;
        let presented: Duration = self.clock.now().into();
        let pointer = CapturePointer {
            cursor: &self.backend.cursor,
            status: &self.cursor_status,
            location: self.pointer.current_location(),
            // A dragged icon is in the mirrors, as the outputs show it.
            dnd_icon: None,
            now: presented,
        };
        let mirrors: Vec<(Rectangle<i32, Logical>, &SceneView)> = outputs
            .iter()
            .filter_map(|output| Some((self.space.output_geometry(output)?, self.capture.mirrors.get(output)?)))
            .collect();
        let Some(device) = self.backend.devices.get_mut(&node) else {
            return;
        };
        let renderer = &mut device.renderer;
        // Captures are sRGB SDR whatever an output shows; the next output render sets its own
        // state again, but nothing else should find the renderer changed behind its back.
        let display_color = renderer.output_color();
        renderer.set_output_color(OutputColorState::SDR);
        let scene = scene::all_outputs_scene(renderer, &mirrors, &geometry, Some(&pointer));
        let pass = CapturePass {
            node,
            scene: Rc::new(scene),
            size: geometry.size,
            scale: geometry.scale,
            presented,
            window: None,
            blur: None,
        };
        let mut submitted: Vec<(InFlightId, Option<OwnedFd>)> = Vec::new();
        for frame in frames {
            let session = frame.session;
            if let Some(capture) = draw_frame(&mut self.capture, renderer, &pass, frame) {
                if let Some(render) = self.capture.renders.get_mut(&session) {
                    render.drawn = Some(now);
                }
                submitted.push(capture);
            }
        }
        renderer.set_output_color(display_color);
        for (id, fence) in submitted {
            self.capture_watch(id, fence);
        }
    }

    /// The cursor half of the capture pass (see the module documentation): draws the pending
    /// frames of cursor sessions' capture sessions whose pointer is over their source and shows
    /// an image the session has not got yet, and has the pass run again for the next step of an
    /// animated cursor. Runs after the cursor sessions were told about the pointer
    /// ([`super::cursor::refresh_cursors`]): it draws the image they saw.
    pub(super) fn capture_cursors(&mut self) {
        if !self.capture.has_cursor_sessions() {
            return;
        }
        let sessions: Vec<(SessionId, CursorSessionId, CaptureSource)> = self
            .capture
            .sessions()
            .filter(|session| !session.stopped)
            .filter_map(|session| match session.kind {
                SessionKind::Cursor(cursor) => Some((session.id, cursor, session.source.clone())),
                SessionKind::Image { .. } => None,
            })
            .collect();
        if sessions.is_empty() {
            return;
        }
        // Nothing is drawn while the session is paused (another VT has the GPU); the frames wait,
        // and the next pass after it becomes active draws them.
        if !self.backend.is_active() {
            return;
        }
        let mut frames: Vec<(PendingFrame, PointerImage)> = Vec::new();
        let mut wake: Option<Duration> = None;
        for (session, cursor, source) in sessions {
            // While the pointer is outside the source (or hidden) the session is paused.
            let seen = self.capture.cursor_sessions.get(&cursor).and_then(|cursor| cursor.image());
            let Some(seen) = seen.cloned() else {
                continue;
            };
            let Some(frame) = self.capture.pending_frame(session) else {
                continue;
            };
            let Some(scale) = self.capture_geometry(&source).map(|geometry| geometry.scale) else {
                continue;
            };
            // The frame waits for an animated cursor's next step at the latest.
            if let Some(step) = self.pointer_animation(scale) {
                wake = Some(wake.map_or(step, |wake| wake.min(step)));
            }
            let Some(pointer) = self.pointer_image(scale).filter(|pointer| pointer.image == seen) else {
                // The image changed since the cursor sessions were told (an animation step in
                // between): the next pass tells them and draws it.
                wake = Some(Duration::ZERO);
                continue;
            };
            // A frame captured under constraints of another size failed when they changed.
            let constraints = self.capture.session(session).and_then(|session| session.constraints.as_ref());
            if !constraints.is_some_and(|constraints| constraints.size == seen.size) {
                continue;
            }
            let size: Size<i32, Physical> = (seen.size.w, seen.size.h).into();
            let render = self.capture.renders.get(&session);
            let has_it = render.is_some_and(|render| {
                render.shown.as_ref() == Some(&seen.key) && render.pipeline.fits(size, pointer.scale())
            });
            if !has_it {
                frames.push((frame, pointer));
            }
        }
        if let Some(wake) = wake {
            self.capture_wake_at(Instant::now() + wake);
        }
        if !frames.is_empty() {
            self.draw_cursor_frames(frames);
        }
    }

    /// Draws `frames` (pending frames of cursor sessions' capture sessions, each with the image it
    /// is to show) on the primary GPU, each image's scene built once for its sessions.
    fn draw_cursor_frames(&mut self, frames: Vec<(PendingFrame, PointerImage)>) {
        let node = self.backend.primary_node;
        let presented: Duration = self.clock.now().into();
        let Some(device) = self.backend.devices.get_mut(&node) else {
            return;
        };
        let renderer = &mut device.renderer;
        // Captures are sRGB SDR whatever an output shows; the next output render sets its own
        // state again, but nothing else should find the renderer changed behind its back.
        let display_color = renderer.output_color();
        renderer.set_output_color(OutputColorState::SDR);
        let mut scenes: Vec<(CursorKey, Rc<CaptureScene>)> = Vec::new();
        let mut submitted: Vec<(InFlightId, Option<OwnedFd>)> = Vec::new();
        for (frame, pointer) in frames {
            let built = scenes
                .iter()
                .find(|(key, _)| *key == pointer.image.key)
                .map(|(_, scene)| scene.clone());
            let scene = built.unwrap_or_else(|| {
                let scene = Rc::new(scene::cursor_scene(renderer, &pointer));
                scenes.push((pointer.image.key.clone(), scene.clone()));
                scene
            });
            let pass = CapturePass {
                node,
                scene,
                size: (pointer.image.size.w, pointer.image.size.h).into(),
                scale: pointer.scale(),
                presented,
                window: None,
                blur: None,
            };
            let (session, pending) = (frame.session, frame.frame);
            let drawn = draw_frame(&mut self.capture, renderer, &pass, frame);
            // Drawn, or the probe found nothing new: the session has this image now. A frame that
            // failed leaves it to the next one, which is drawn whole.
            let has_it =
                drawn.is_some() || self.capture.pending_frame(session).is_some_and(|frame| frame.frame == pending);
            if let Some(render) = self.capture.renders.get_mut(&session).filter(|_| has_it) {
                render.shown = Some(pointer.image.key.clone());
            }
            submitted.extend(drawn);
        }
        renderer.set_output_color(display_color);
        for (id, fence) in submitted {
            self.capture_watch(id, fence);
        }
    }

    /// Runs the capture pass again at `deadline` at the latest, even if no event comes by then: a
    /// resize settling and a frame the rate limit held back must not wait for the next input
    /// event or commit. One timer serves every such deadline; an earlier one replaces it.
    pub(super) fn capture_wake_at(&mut self, deadline: Instant) {
        let schedule = &mut self.capture.schedule;
        if schedule.wake.as_ref().is_some_and(|(armed, _)| *armed <= deadline) {
            return;
        }
        if let Some((_, token)) = schedule.wake.take() {
            self.handle.remove(token);
        }
        // The pass runs after every event the loop dispatches, this timer's included.
        let inserted = self.handle.insert_source(Timer::from_deadline(deadline), |_, _, state| {
            state.capture.schedule.wake = None;
            TimeoutAction::Drop
        });
        match inserted {
            Ok(token) => self.capture.schedule.wake = Some((deadline, token)),
            Err(err) => warn!("cannot schedule the capture pass: {}", err.error),
        }
    }

    /// A frame of `window` (listed as `identifier`) was delivered: when the display shows the
    /// window nowhere (it is covered, off-screen or on no output), the window gets its frame
    /// callbacks from here. The display sends such a window its callbacks once a second at most,
    /// or never when it is on no output, and a client that waits for them before drawing would
    /// stall its stream; this way the capturing client's pace drives it. A window the display
    /// shows draws at the display's pace, which the capture follows.
    fn capture_frame_callbacks(&mut self, identifier: &ToplevelId, window: &Window) {
        let Some(output) = self.hidden_window_output(window) else {
            return;
        };
        if let Some(captured) = self.capture.windows.get_mut(identifier) {
            captured.callbacks.sent(Instant::now());
        }
        window.send_frame(&output, self.clock.now(), None, |_, _| Some(output.clone()));
    }

    /// The pending frame of `session`, a session on `window` (listed as `identifier`), found
    /// nothing new at `now`. Its client may have committed only to ask for its next frame
    /// callback, and a hidden window gets that only from the capture: it gets its callbacks as
    /// after a delivered frame, but at most once per refresh of the output they are sent for.
    /// When that is too early, the session stays due and the pass runs again once it may.
    fn capture_idle_callbacks(&mut self, session: SessionId, identifier: &ToplevelId, window: &Window, now: Instant) {
        let Some(output) = self.hidden_window_output(window) else {
            return;
        };
        let interval = callback_interval(output.current_mode().map_or(0, |mode| mode.refresh));
        let paced = self
            .capture
            .windows
            .get_mut(identifier)
            .map(|captured| captured.callbacks.try_send(now, interval));
        if let Some(Err(next)) = paced {
            self.capture.schedule.due.insert(session);
            self.capture_wake_at(next);
            return;
        }
        window.send_frame(&output, self.clock.now(), None, |_, _| Some(output.clone()));
    }

    /// The output a hidden `window` gets its frame callbacks from the capture for; `None` when
    /// the display shows the window (it draws at the display's pace), and for a window that is
    /// minimized or closed. A window parked on a hidden workspace gets them for its workspace's
    /// output (the first output while that one is gone), whose refresh rate is the one it would
    /// draw at when shown.
    pub(crate) fn hidden_window_output(&self, window: &Window) -> Option<Output> {
        if self.space.element_location(window).is_none() {
            if !window.alive() || !self.workspaces.set.is_hidden_member(window) {
                return None;
            }
            return self
                .window_workspace_output(window)
                .or_else(|| self.space.outputs().next().cloned());
        }
        let surface = window.wl_surface()?;
        let shown = with_states(&surface, |states| surface_primary_scanout_output(&surface, states)).is_some();
        if shown {
            return None;
        }
        self.space.outputs().next().cloned()
    }
}

/// How often a hidden captured window gets frame callbacks from the capture when it has nothing
/// new to show: once per refresh of an output of `refresh` mHz, as the display would send them
/// (60 Hz when the mode does not say), and never more often than a window session is drawn.
pub fn callback_interval(refresh: i32) -> Duration {
    let refresh = if refresh > 0 { refresh } else { 60_000 };
    Duration::from_nanos(1_000_000_000_000 / refresh as u64).max(MIN_WINDOW_FRAME_INTERVAL)
}

/// When the capture last sent a hidden captured window its frame callbacks, to pace those it
/// sends while the window has nothing new to show.
#[derive(Debug, Default)]
pub struct CallbackPace {
    last: Option<Instant>,
}

impl CallbackPace {
    /// Callbacks were sent at `now`, after a delivered frame (the capturing client paces those).
    pub fn sent(&mut self, now: Instant) {
        self.last = Some(now);
    }

    /// Whether callbacks may be sent at `now`, at most once per `interval`: `Ok` counts them as
    /// sent, `Err` holds the instant they may be sent at.
    pub fn try_send(&mut self, now: Instant, interval: Duration) -> Result<(), Instant> {
        if let Some(next) = self.last.map(|last| last + interval).filter(|next| *next > now) {
            return Err(next);
        }
        self.last = Some(now);
        Ok(())
    }
}

/// A pending frame of a window session the capture pass draws.
struct WindowFrame {
    frame: PendingFrame,
    /// The window's identifier in the list.
    identifier: ToplevelId,
    place: WindowPlace,
    /// How it is drawn ([`Skarn::window_frame_geometry`]).
    geometry: SourceGeometry,
    /// The X11 windows drawn over it ([`scene::companions`]).
    companions: Vec<(Window, Point<i32, Logical>)>,
}

/// Draws `frame` from `pass`'s scene if the scene shows something the session has not
/// delivered yet, and hands it to the GPU: the capture to watch and its fence (`None` when the
/// GPU is done already). Fails the frame when that goes wrong.
fn draw_frame(
    capture: &mut CaptureState,
    renderer: &mut VulkanRenderer,
    pass: &CapturePass,
    frame: PendingFrame,
) -> Option<(InFlightId, Option<OwnedFd>)> {
    if !frame.buffer.is_alive() {
        // Destroyed after `capture`: a runtime error the client may retry with another buffer.
        capture.frame_failed(frame.frame, FailureReason::Unknown);
        return None;
    }
    let render = capture
        .renders
        .entry(frame.session)
        .or_insert_with(|| SessionRender::new(pass.size, pass.scale));
    if !render.pipeline.fits(pass.size, pass.scale) {
        // Damage tracking starts over, and the first frame is drawn whole. A staging texture
        // of the buffer size is kept: a window being resized is drawn into buffers of the same
        // size at a new scale with every step.
        render.pipeline = ScenePipeline::new(pass.size, pass.scale);
    }
    let elements = pass.scene.elements(frame.paint_cursors);
    let clear = pass.scene.clear();
    // Nothing new: the frame waits for the source to change.
    let new = render.pipeline.probe(&elements, clear)?;
    // The frame will be drawn: the backdrops' pictures are brought up to date first.
    if let Some(blur) = &pass.blur {
        blur.borrow_mut().execute(renderer, &pass.scene);
    }
    let client: Vec<Rectangle<i32, Physical>> = frame.damage.iter().copied().map(as_physical).collect();
    let buffer_id = frame.buffer.id();
    let stale = render.pipeline.history.stale(&buffer_id, &client, &new);
    let drawn = match &frame.target {
        CaptureBuffer::Dmabuf(_) if frame.shape.is_some() => Err(Failure::Shaped),
        CaptureBuffer::Dmabuf(dmabuf) => draw_dmabuf(renderer, render, dmabuf, &elements, clear, stale),
        CaptureBuffer::Shm(format) => {
            draw_shm(renderer, render, &frame.buffer, *format, &elements, clear, stale, frame.shape)
        }
    };
    match drawn {
        Ok((target, fence)) => {
            render.pipeline.history.record(buffer_id, new.clone());
            capture.frame_in_flight(frame.frame);
            let id = InFlightId(capture.next_id());
            let entry = InFlight {
                frame: frame.frame,
                session: frame.session,
                node: pass.node,
                damage: match frame.shape {
                    Some(shape) => new.into_iter().filter_map(|rect| shape.place(as_buffer(rect))).collect(),
                    None => new.into_iter().map(as_buffer).collect(),
                },
                presented: pass.presented,
                target,
                _scene: pass.scene.clone(),
                window: pass.window.clone(),
            };
            capture.in_flight.insert(id, entry);
            Some((id, fence))
        }
        Err(failure) => {
            capture.renders.remove(&frame.session);
            capture.mark_stale(frame.session);
            let reason = match failure {
                Failure::Bind(err) => {
                    debug!(session = frame.session.0, "cannot render into the capture dma-buf: {err}");
                    FailureReason::BufferConstraints
                }
                Failure::Shaped => {
                    debug!(session = frame.session.0, "a dma-buf for a part of an output, or a turned one");
                    FailureReason::BufferConstraints
                }
                Failure::Render(err) => {
                    warn!(session = frame.session.0, "capture failed: {err}");
                    FailureReason::Unknown
                }
            };
            capture.frame_failed(frame.frame, reason);
            None
        }
    }
}

/// Draws `frame` from `scene`, drawn for buffers of `size` at scale 1, as the output hook and
/// the capture pass do, on `renderer`'s device.
#[cfg(test)]
pub(super) fn draw_test_frame(
    capture: &mut CaptureState,
    renderer: &mut VulkanRenderer,
    scene: &Rc<CaptureScene>,
    size: Size<i32, Physical>,
    frame: PendingFrame,
) -> Option<(InFlightId, Option<OwnedFd>)> {
    let pass = CapturePass {
        node: renderer.render_node().expect("the renderer's render node"),
        scene: scene.clone(),
        size,
        scale: Scale::from(1.0),
        presented: Duration::ZERO,
        window: None,
        blur: None,
    };
    draw_frame(capture, renderer, &pass, frame)
}

/// Finishes capture `id` of [`draw_test_frame`] once the GPU is done with it, as
/// [`Skarn::capture_gpu_done`] does: an shm frame is copied into its buffer, and the frame is
/// `ready`.
#[cfg(test)]
pub(super) fn finish_test_frame(capture: &mut CaptureState, renderer: &mut VulkanRenderer, id: InFlightId) {
    let entry = capture.in_flight.remove(&id).expect("a capture in flight");
    if let Target::Shm {
        buffer,
        region,
        readback,
        turn,
    } = &entry.target
    {
        copy_into_shm(renderer, readback, buffer, *region, *turn).expect("the copy into the shm buffer");
    }
    capture.frame_ready(entry.frame, &entry.damage, entry.presented);
}

/// Renders into the client's `dmabuf`, redrawing `stale` besides what changed since the
/// session's last frame. Returns the target to keep and the fence to wait for.
fn draw_dmabuf(
    renderer: &mut VulkanRenderer,
    render: &mut SessionRender,
    dmabuf: &Dmabuf,
    elements: &[PaintElement<'_>],
    clear: Color32F,
    stale: Vec<Rectangle<i32, Physical>>,
) -> Result<(Target, Option<OwnedFd>), Failure> {
    let mut dmabuf = dmabuf.clone();
    let sync = {
        let mut target = renderer.bind(&mut dmabuf).map_err(Failure::Bind)?;
        render
            .pipeline
            .paint(renderer, &mut target, elements, clear, stale)
            .map_err(Failure::Render)?
    };
    // The painter moved on without the staging texture.
    if let Some(staging) = &mut render.staging {
        staging.current = false;
    }
    Ok((Target::Dmabuf { _dmabuf: dmabuf }, fence_fd(&sync)))
}

/// Renders into the session's staging texture and reads back the part of it `buffer` lacks
/// (`stale`); for a frame with a `shape`, all the frame shows, which fills its buffer. Returns
/// the target to keep and the fence to wait for.
#[allow(clippy::too_many_arguments)]
fn draw_shm(
    renderer: &mut VulkanRenderer,
    render: &mut SessionRender,
    buffer: &WlBuffer,
    format: wl_shm::Format,
    elements: &[PaintElement<'_>],
    clear: Color32F,
    stale: Vec<Rectangle<i32, Physical>>,
    shape: Option<Shape>,
) -> Result<(Target, Option<OwnedFd>), Failure> {
    let Some((fourcc, read_as)) = shm_fourccs(format) else {
        return Err(Failure::Render(VulkanError::UnsupportedShmFormat(format)));
    };
    let size = render.pipeline.size();
    let texture_size: Size<i32, Buffer> = (size.w, size.h).into();
    let mut staging = match render.staging.take() {
        Some(staging) if staging.fourcc == fourcc && staging.texture.size() == texture_size => staging,
        _ => Staging {
            texture: renderer.create_buffer(fourcc, texture_size).map_err(Failure::Render)?,
            fourcc,
            current: false,
        },
    };
    // A texture that does not hold the last frame is drawn whole.
    let inject = if staging.current {
        Vec::new()
    } else {
        vec![Rectangle::from_size(size)]
    };
    {
        let mut target = renderer.bind(&mut staging.texture).map_err(Failure::Render)?;
        // The readback waits for the render on the GPU (the texture's layout barriers order
        // them), so only its fence matters.
        let _ = render
            .pipeline
            .paint(renderer, &mut target, elements, clear, inject)
            .map_err(Failure::Render)?;
    }
    staging.current = true;
    // What is read back, where it goes in the buffer, and how it is turned on the way.
    let (read, region, turn) = match shape {
        Some(shape) => (
            shape.crop,
            Rectangle::from_size(shape.buffer_size()),
            (shape.transform != Transform::Normal).then_some((shape.crop.size, shape.transform)),
        ),
        None => {
            let region = stale
                .into_iter()
                .reduce(Rectangle::merge)
                .map_or_else(|| Rectangle::from_size(texture_size), as_buffer);
            (region, region, None)
        }
    };
    let PendingReadback { mapping, fence } = renderer
        .copy_texture_async(&staging.texture, read, read_as)
        .map_err(Failure::Render)?;
    render.staging = Some(staging);
    let target = Target::Shm {
        buffer: buffer.clone(),
        region,
        readback: mapping,
        turn,
    };
    Ok((target, fence))
}

/// The staging texture fourcc for an shm buffer of `format`, and the fourcc to read it back as:
/// the texture has the buffer's byte order, with alpha (offscreen textures always have it), and
/// an `X` buffer reads its `A` sibling as it is.
fn shm_fourccs(format: wl_shm::Format) -> Option<(Fourcc, Fourcc)> {
    match format {
        wl_shm::Format::Argb8888 => Some((Fourcc::Argb8888, Fourcc::Argb8888)),
        wl_shm::Format::Xrgb8888 => Some((Fourcc::Argb8888, Fourcc::Xrgb8888)),
        wl_shm::Format::Abgr8888 => Some((Fourcc::Abgr8888, Fourcc::Abgr8888)),
        wl_shm::Format::Xbgr8888 => Some((Fourcc::Abgr8888, Fourcc::Xbgr8888)),
        _ => None,
    }
}

/// The fd that becomes readable when `sync` is reached; `None` when it is already, or when it
/// cannot be exported (then it has been waited for here).
pub(crate) fn fence_fd(sync: &SyncPoint) -> Option<OwnedFd> {
    if sync.is_reached() {
        return None;
    }
    let fd = sync.export();
    if fd.is_none() && sync.wait().is_err() {
        warn!("interrupted while waiting for a capture render");
    }
    fd
}

/// Copies the capture read back into `readback` to `region` of the shm `buffer`, turned first
/// when `turn` says how ([`Target::Shm`]).
fn copy_into_shm(
    renderer: &mut VulkanRenderer,
    readback: &VulkanTextureMapping,
    buffer: &WlBuffer,
    region: Rectangle<i32, Buffer>,
    turn: Option<(Size<i32, Buffer>, Transform)>,
) -> Result<(), String> {
    // The fence was readable (or there was none): this does not wait.
    let pixels = renderer.map_texture(readback).map_err(|err| err.to_string())?;
    let turned;
    let pixels = match turn {
        Some((size, transform)) => {
            turned = turn_pixels(pixels, size, transform).ok_or("the readback is smaller than the frame")?;
            &turned[..]
        }
        None => pixels,
    };
    let copied = with_buffer_contents_mut(buffer, |ptr, len, data| {
        // SAFETY: `with_buffer_contents_mut` maps the pool for the duration of the closure and
        // guarantees `ptr` points to `len` writable bytes; the slice does not outlive it.
        let pool = unsafe { std::slice::from_raw_parts_mut(ptr, len) };
        copy_rows(pool, &data, region, pixels)
    });
    match copied {
        Ok(true) => Ok(()),
        Ok(false) => Err("the region does not fit the buffer".to_owned()),
        Err(err) => Err(format!("the buffer cannot be written: {err}")),
    }
}

/// Copies the tightly packed, top-down rows of `pixels` (4 bytes per pixel) to `region` of the
/// buffer `data` describes in `pool`. `false`, copying nothing, when anything does not fit.
fn copy_rows(pool: &mut [u8], data: &BufferData, region: Rectangle<i32, Buffer>, pixels: &[u8]) -> bool {
    let bounds = Rectangle::<i32, Buffer>::from_size((data.width, data.height).into());
    if region.is_empty() || !bounds.contains_rect(region) || data.offset < 0 || data.stride < data.width * 4 {
        return false;
    }
    let (offset, stride) = (data.offset as usize, data.stride as usize);
    let (x, y, w, h) = (
        region.loc.x as usize,
        region.loc.y as usize,
        region.size.w as usize,
        region.size.h as usize,
    );
    let row = w * 4;
    let last = offset + (y + h - 1) * stride + x * 4 + row;
    if pixels.len() < row * h || last > pool.len() {
        return false;
    }
    for (line, source) in pixels.chunks_exact(row).take(h).enumerate() {
        let start = offset + (y + line) * stride + x * 4;
        pool[start..start + row].copy_from_slice(source);
    }
    true
}

/// The tightly packed, top-down rows of `pixels` (4 bytes per pixel, `size` of them) turned by
/// `transform`: each pixel goes where [`Transform::transform_rect_in`] puts it, so an upright
/// picture of an output comes out as the monitor is wired. `None` when `pixels` is too short.
fn turn_pixels(pixels: &[u8], size: Size<i32, Buffer>, transform: Transform) -> Option<Vec<u8>> {
    let (w, h) = (usize::try_from(size.w).ok()?, usize::try_from(size.h).ok()?);
    let pixels = pixels.get(..w * h * 4)?;
    let turned_width = transform.transform_size(size).w as usize;
    let mut turned = vec![0; pixels.len()];
    for (y, row) in pixels.chunks_exact(w.max(1) * 4).enumerate() {
        for (x, pixel) in row.chunks_exact(4).enumerate() {
            let (to_x, to_y) = match transform {
                Transform::Normal => (x, y),
                Transform::_90 => (h - 1 - y, x),
                Transform::_180 => (w - 1 - x, h - 1 - y),
                Transform::_270 => (y, w - 1 - x),
                Transform::Flipped => (w - 1 - x, y),
                Transform::Flipped90 => (h - 1 - y, w - 1 - x),
                Transform::Flipped180 => (x, h - 1 - y),
                Transform::Flipped270 => (y, x),
            };
            let at = (to_y * turned_width + to_x) * 4;
            turned[at..at + 4].copy_from_slice(pixel);
        }
    }
    Some(turned)
}

/// A rectangle of an upright capture in buffer coordinates, as the trackers see it.
fn as_physical(rect: Rectangle<i32, Buffer>) -> Rectangle<i32, Physical> {
    Rectangle::new((rect.loc.x, rect.loc.y).into(), (rect.size.w, rect.size.h).into())
}

/// A rectangle of an upright capture as the protocol reports it.
fn as_buffer(rect: Rectangle<i32, Physical>) -> Rectangle<i32, Buffer> {
    Rectangle::new((rect.loc.x, rect.loc.y).into(), (rect.size.w, rect.size.h).into())
}

#[cfg(test)]
mod tests {
    use smithay::backend::renderer::{
        element::{solid::SolidColorRenderElement, Id, Kind},
        utils::CommitCounter,
    };

    use super::*;
    use crate::{
        backend::render_elements::{ColorManaged, SkarnRenderElement},
        capture::pipeline::DamageHistory,
        color::ImageDescription,
    };

    /// `elements` as the painter takes them.
    fn paint_list(elements: &[SkarnRenderElement]) -> Vec<PaintElement<'_>> {
        elements.iter().map(PaintElement::Scene).collect()
    }

    fn data(width: i32, height: i32, stride: i32, offset: i32) -> BufferData {
        BufferData {
            offset,
            width,
            height,
            stride,
            format: wl_shm::Format::Xrgb8888,
        }
    }

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Buffer> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    #[test]
    fn rows_land_at_the_region_in_the_buffer() {
        // A 4 × 3 buffer with a stride of 5 pixels, 8 bytes into the pool.
        let mut pool = vec![0u8; 8 + 5 * 4 * 3];
        let pixels: Vec<u8> = (1..=16).collect(); // 2 × 2 pixels
        assert!(copy_rows(&mut pool, &data(4, 3, 20, 8), rect(1, 1, 2, 2), &pixels));
        let at = |x: usize, y: usize| &pool[8 + y * 20 + x * 4..8 + y * 20 + x * 4 + 4];
        assert_eq!(at(1, 1), [1, 2, 3, 4]);
        assert_eq!(at(2, 1), [5, 6, 7, 8]);
        assert_eq!(at(1, 2), [9, 10, 11, 12]);
        assert_eq!(at(2, 2), [13, 14, 15, 16]);
        // Nothing else was touched.
        let touched: usize = pool.iter().filter(|byte| **byte != 0).count();
        assert_eq!(touched, 16);
    }

    /// Turned pixels are where [`Transform::transform_rect_in`] puts them, for every transform.
    #[test]
    fn pixels_are_turned_as_the_transform_places_them() {
        let size: Size<i32, Buffer> = (5, 3).into();
        // Every pixel holds its own upright position.
        let pixels: Vec<u8> = (0..3).flat_map(|y| (0..5).flat_map(move |x| [x, y, 7, 9])).collect();
        let transforms = [
            Transform::Normal,
            Transform::_90,
            Transform::_180,
            Transform::_270,
            Transform::Flipped,
            Transform::Flipped90,
            Transform::Flipped180,
            Transform::Flipped270,
        ];
        for transform in transforms {
            let turned = turn_pixels(&pixels, size, transform).expect("all the pixels are there");
            assert_eq!(turned.len(), pixels.len());
            let width = transform.transform_size(size).w;
            for y in 0..3 {
                for x in 0..5 {
                    let to = transform.transform_rect_in(rect(x, y, 1, 1), &size).loc;
                    let at = ((to.y * width + to.x) * 4) as usize;
                    assert_eq!(turned[at..at + 4], [x as u8, y as u8, 7, 9], "{transform:?}: pixel ({x}, {y})");
                }
            }
        }
        assert_eq!(turn_pixels(&pixels[4..], size, Transform::_90), None, "a readback that is too short");
        assert_eq!(turn_pixels(&[], (0, 0).into(), Transform::_90), Some(Vec::new()));
    }

    #[test]
    fn a_region_that_does_not_fit_copies_nothing() {
        let mut pool = vec![0u8; 4 * 4 * 4];
        let pixels = vec![0xffu8; 4 * 4 * 4];
        let square = data(4, 4, 16, 0);
        assert!(!copy_rows(&mut pool, &square, rect(2, 2, 4, 1), &pixels), "outside the buffer");
        assert!(!copy_rows(&mut pool, &square, rect(0, 0, 0, 0), &pixels), "empty");
        assert!(!copy_rows(&mut pool, &square, rect(0, 0, 4, 4), &pixels[..16]), "too few pixels");
        assert!(!copy_rows(&mut pool, &data(4, 4, 16, 4), rect(0, 0, 4, 4), &pixels), "past the pool");
        assert!(!copy_rows(&mut pool, &data(4, 4, 8, 0), rect(0, 0, 1, 1), &pixels), "stride too short");
        assert!(pool.iter().all(|byte| *byte == 0));
        assert!(copy_rows(&mut pool, &square, rect(0, 0, 4, 4), &pixels), "exactly fitting");
    }

    /// Where the moving square of [`gpu_scene`] is in `frame`.
    fn square_at(frame: i32) -> (i32, i32) {
        (frame * 7 % 50, frame * 5 % 36)
    }

    /// A red 10 × 10 square that moves every frame, in front of a blue background.
    fn gpu_scene(frame: i32, square: &Id, background: &Id) -> Vec<SkarnRenderElement> {
        let solid = |id: &Id, rect: Rectangle<i32, Physical>, color| {
            let commit = CommitCounter::default();
            let element = SolidColorRenderElement::new(id.clone(), rect, commit, color, Kind::Unspecified);
            SkarnRenderElement::Solid(ColorManaged::new(element, ImageDescription::SDR_SRGB, &OutputColorState::SDR))
        };
        let (x, y) = square_at(frame);
        vec![
            solid(square, Rectangle::new((x, y).into(), (10, 10).into()), Color32F::new(1.0, 0.0, 0.0, 1.0)),
            solid(background, Rectangle::from_size((64, 48).into()), Color32F::new(0.0, 0.0, 1.0, 1.0)),
        ]
    }

    /// Checks that `rows` (`stride` bytes apart, 4 bytes per pixel in memory order B, G, R, A)
    /// show frame `frame` of [`gpu_scene`].
    fn check_frame(rows: &[u8], stride: usize, frame: i32, what: &str) {
        let (sx, sy) = square_at(frame);
        for y in 0..48 {
            for x in 0..64 {
                let at = y as usize * stride + x as usize * 4;
                let inside = (sx..sx + 10).contains(&x) && (sy..sy + 10).contains(&y);
                let expected: [u8; 4] = if inside { [0, 0, 255, 255] } else { [255, 0, 0, 255] };
                let pixel = &rows[at..at + 4];
                let close = pixel.iter().zip(expected).all(|(got, want)| got.abs_diff(want) <= 1);
                assert!(close, "{what}, frame {frame}: pixel ({x}, {y}) is {pixel:?}, expected {expected:?}");
            }
        }
    }

    /// The pipeline on the GPU: frames drawn into a rotation of targets (as into a client's
    /// dma-bufs) come out exactly like the scene, and so do shm buffers that get only the region
    /// they lack from a staging texture that always holds the last frame.
    #[test]
    #[ignore = "needs a Vulkan device: cargo test -- --ignored"]
    fn rotating_targets_and_shm_buffers_are_exact_on_the_gpu() {
        let mut renderer = VulkanRenderer::new_for_any_device().expect("a Vulkan device");
        renderer.set_output_color(OutputColorState::SDR);
        let size: Size<i32, Physical> = (64, 48).into();
        let texture_size: Size<i32, Buffer> = (64, 48).into();
        let clear = Color32F::new(0.0, 0.0, 0.0, 1.0);
        let (square, background) = (Id::new(), Id::new());

        // Three targets in turn: each is brought up to date from whatever frame it holds.
        let mut pipeline = ScenePipeline::new(size, Scale::from(1.0));
        let mut history = DamageHistory::<usize>::new(size);
        let mut targets: Vec<VulkanTexture> = (0..3)
            .map(|_| renderer.create_buffer(Fourcc::Argb8888, texture_size).unwrap())
            .collect();
        for frame in 0..12 {
            let elements = gpu_scene(frame, &square, &background);
            let new = pipeline.probe(&elements, clear).expect("the square moved");
            let index = frame as usize % targets.len();
            let stale = history.stale(&index, &[], &new);
            {
                let mut target = renderer.bind(&mut targets[index]).unwrap();
                let _ = pipeline.paint(&mut renderer, &mut target, &paint_list(&elements), clear, stale).unwrap();
            }
            history.record(index, new);
            let whole = Rectangle::from_size(texture_size);
            let mapping = renderer.copy_texture(&targets[index], whole, Fourcc::Argb8888).unwrap();
            check_frame(renderer.map_texture(&mapping).unwrap(), 64 * 4, frame, "target");
            assert_eq!(pipeline.probe(&elements, clear), None, "frame {frame} is not new twice");
        }

        // Two shm buffers in turn, with padded rows, fed from one staging texture.
        let mut pipeline = ScenePipeline::new(size, Scale::from(1.0));
        let mut history = DamageHistory::<usize>::new(size);
        let mut staging = renderer.create_buffer(Fourcc::Argb8888, texture_size).unwrap();
        let stride = 64 * 4 + 16;
        let mut pools = vec![vec![0u8; stride * 48]; 2];
        let layout = data(64, 48, stride as i32, 0);
        for frame in 0..12 {
            let elements = gpu_scene(frame, &square, &background);
            let new = pipeline.probe(&elements, clear).expect("the square moved");
            let index = frame as usize % pools.len();
            let stale = history.stale(&index, &[], &new);
            let inject = if frame == 0 { vec![Rectangle::from_size(size)] } else { Vec::new() };
            {
                let mut target = renderer.bind(&mut staging).unwrap();
                let _ = pipeline.paint(&mut renderer, &mut target, &paint_list(&elements), clear, inject).unwrap();
            }
            history.record(index, new);
            let region = stale.into_iter().reduce(Rectangle::merge).map(as_buffer).unwrap();
            let PendingReadback { mapping, fence } =
                renderer.copy_texture_async(&staging, region, Fourcc::Xrgb8888).unwrap();
            if let Some(fence) = fence {
                let mut fds = [PollFd::new(&fence, PollFlags::IN)];
                poll(&mut fds, None).unwrap();
            }
            let pixels = renderer.map_texture(&mapping).unwrap();
            assert!(copy_rows(&mut pools[index], &layout, region, pixels));
            check_frame(&pools[index], stride, frame, "shm buffer");
            // Past its first use a buffer gets only the part it lacks.
            let whole = Rectangle::from_size(texture_size);
            assert_eq!(region == whole, frame < pools.len() as i32, "frame {frame} read back {region:?}");
        }
    }

    /// A window resized while its sessions keep their buffer size is drawn at a new scale, by a
    /// new pipeline, into the staging texture the session kept: the new pipeline's first frame
    /// is drawn whole, so nothing of the old frames remains.
    #[test]
    #[ignore = "needs a Vulkan device: cargo test -- --ignored"]
    fn a_new_pipeline_redraws_a_kept_staging_texture_whole() {
        let mut renderer = VulkanRenderer::new_for_any_device().expect("a Vulkan device");
        renderer.set_output_color(OutputColorState::SDR);
        let size: Size<i32, Physical> = (64, 48).into();
        let texture_size: Size<i32, Buffer> = (64, 48).into();
        let clear = Color32F::new(0.0, 0.0, 0.0, 1.0);
        let (square, background) = (Id::new(), Id::new());
        let mut staging = renderer.create_buffer(Fourcc::Argb8888, texture_size).unwrap();

        let mut old = ScenePipeline::new(size, Scale::from(1.0));
        let elements = gpu_scene(0, &square, &background);
        let _ = old.probe(&elements, clear).expect("the first frame");
        {
            let mut target = renderer.bind(&mut staging).unwrap();
            let whole = vec![Rectangle::from_size(size)];
            let _ = old.paint(&mut renderer, &mut target, &paint_list(&elements), clear, whole).unwrap();
        }

        // Only the square, elsewhere, drawn by a pipeline for another scale without any injected
        // damage, as an shm frame into a current staging texture is. Nothing covers where the
        // square was: only a whole redraw clears it.
        let mut new = ScenePipeline::new(size, Scale::from(2.0));
        let element = SolidColorRenderElement::new(
            square.clone(),
            Rectangle::new((40, 30).into(), (10, 10).into()),
            CommitCounter::default(),
            Color32F::new(1.0, 0.0, 0.0, 1.0),
            Kind::Unspecified,
        );
        let elements = vec![SkarnRenderElement::Solid(ColorManaged::new(
            element,
            ImageDescription::SDR_SRGB,
            &OutputColorState::SDR,
        ))];
        assert_eq!(new.probe(&elements, clear), Some(vec![Rectangle::from_size(size)]));
        {
            let mut target = renderer.bind(&mut staging).unwrap();
            let _ = new.paint(&mut renderer, &mut target, &paint_list(&elements), clear, Vec::new()).unwrap();
        }
        let mapping = renderer
            .copy_texture(&staging, Rectangle::from_size(texture_size), Fourcc::Argb8888)
            .unwrap();
        let pixels = renderer.map_texture(&mapping).unwrap();
        let at = |x: usize, y: usize| &pixels[y * 64 * 4 + x * 4..y * 64 * 4 + x * 4 + 4];
        assert_eq!(at(5, 5), [0, 0, 0, 255], "the old square and background are cleared");
        assert_eq!(at(60, 5), [0, 0, 0, 255], "the old background is cleared");
        assert_eq!(at(45, 35), [0, 0, 255, 255], "the square is where it is now");
    }

    /// A frame of a cursor session's capture session holds the compositor's cursor image exactly,
    /// translucent pixels included: drawn pixel for pixel over transparent, as premultiplied
    /// ARGB8888 like the image itself. The same image again is nothing new.
    #[test]
    #[ignore = "needs a Vulkan device: cargo test -- --ignored"]
    fn cursor_images_are_drawn_pixel_for_pixel_on_the_gpu() {
        use smithay::{backend::renderer::element::memory::MemoryRenderBuffer, utils::Transform};

        use crate::{capture::cursor::PointerImage, cursor::CursorFrame};

        // With `SKARN_VK_VALIDATION=1` the validation layer's messages are printed (`--nocapture`).
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        let mut renderer = VulkanRenderer::new_for_any_device().expect("a Vulkan device");
        renderer.set_output_color(OutputColorState::SDR);
        // 5 × 3 premultiplied pixels (B, G, R, A): opaque, translucent and clear columns, each
        // row with other colours.
        let (width, height) = (5, 3);
        let mut pixels: Vec<u8> = Vec::new();
        for y in 0..height {
            for alpha in [255u8, 200, 128, 1, 0] {
                let channel = |share: u32| (u32::from(alpha) * share / 4) as u8;
                pixels.extend([channel(y + 1), channel(3 - y), channel(2), alpha]);
            }
        }
        let frame = CursorFrame {
            nominal_size: 3,
            width,
            height,
            hotspot: (2, 1).into(),
            delay: Duration::ZERO,
            buffer: MemoryRenderBuffer::from_slice(
                &pixels,
                Fourcc::Argb8888,
                (width as i32, height as i32),
                1,
                Transform::Normal,
                None,
            ),
            pixels: pixels.clone().into(),
            index: 0,
            generation: 0,
        };
        let pointer = PointerImage::named(frame, Scale::from(1.0));
        assert_eq!(pointer.image.size, Size::from((5, 3)));

        let scene = scene::cursor_scene(&mut renderer, &pointer);
        let size: Size<i32, Physical> = (5, 3).into();
        let mut pipeline = ScenePipeline::new(size, pointer.scale());
        let elements = scene.elements(false);
        let whole = Rectangle::from_size(size);
        assert_eq!(pipeline.probe(&elements, scene.clear()), Some(vec![whole]), "a new image, whole");
        let texture_size: Size<i32, Buffer> = (5, 3).into();
        let mut texture = renderer.create_buffer(Fourcc::Argb8888, texture_size).unwrap();
        {
            let mut target = renderer.bind(&mut texture).unwrap();
            let _ = pipeline
                .paint(&mut renderer, &mut target, &elements, scene.clear(), vec![whole])
                .unwrap();
        }
        let mapping = renderer
            .copy_texture(&texture, Rectangle::from_size(texture_size), Fourcc::Argb8888)
            .unwrap();
        assert_eq!(renderer.map_texture(&mapping).unwrap(), &pixels[..]);
        assert_eq!(pipeline.probe(&elements, scene.clear()), None, "the same image is nothing new");
    }

    /// A compositor cursor image larger than the pointer's limit is drawn scaled down into the
    /// smaller buffer its session has: all of it, filling that buffer.
    #[test]
    #[ignore = "needs a Vulkan device: cargo test -- --ignored"]
    fn oversized_cursor_images_are_drawn_scaled_down_on_the_gpu() {
        use smithay::{backend::renderer::element::memory::MemoryRenderBuffer, utils::Transform};

        use crate::{
            capture::cursor::{PointerImage, MAX_POINTER_SIZE},
            cursor::CursorFrame,
        };

        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        let mut renderer = VulkanRenderer::new_for_any_device().expect("a Vulkan device");
        renderer.set_output_color(OutputColorState::SDR);
        // 1024 x 8 opaque pixels: blue on the left half, red on the right.
        let (width, height) = (1024u32, 8u32);
        let mut pixels: Vec<u8> = Vec::new();
        for _ in 0..height {
            for x in 0..width {
                pixels.extend(if x < width / 2 {
                    [255, 0, 0, 255]
                } else {
                    [0, 0, 255, 255]
                });
            }
        }
        let frame = CursorFrame {
            nominal_size: 1024,
            width,
            height,
            hotspot: (512, 4).into(),
            delay: Duration::ZERO,
            buffer: MemoryRenderBuffer::from_slice(
                &pixels,
                Fourcc::Argb8888,
                (width as i32, height as i32),
                1,
                Transform::Normal,
                None,
            ),
            pixels: pixels.clone().into(),
            index: 0,
            generation: 0,
        };
        let pointer = PointerImage::named(frame, Scale::from(1.0));
        let (w, h) = (MAX_POINTER_SIZE, 2);
        assert_eq!(pointer.image.size, Size::from((w, h)));
        assert_eq!(pointer.image.hotspot, Point::from((128, 1)));

        let scene = scene::cursor_scene(&mut renderer, &pointer);
        let size: Size<i32, Physical> = (w, h).into();
        let mut pipeline = ScenePipeline::new(size, pointer.scale());
        let elements = scene.elements(false);
        let whole = Rectangle::from_size(size);
        assert_eq!(pipeline.probe(&elements, scene.clear()), Some(vec![whole]));
        let texture_size: Size<i32, Buffer> = (w, h).into();
        let mut texture = renderer.create_buffer(Fourcc::Argb8888, texture_size).unwrap();
        {
            let mut target = renderer.bind(&mut texture).unwrap();
            let _ = pipeline
                .paint(&mut renderer, &mut target, &elements, scene.clear(), vec![whole])
                .unwrap();
        }
        let mapping = renderer
            .copy_texture(&texture, Rectangle::from_size(texture_size), Fourcc::Argb8888)
            .unwrap();
        let drawn = renderer.map_texture(&mapping).unwrap();
        let at = |x: usize, y: usize| &drawn[(y * w as usize + x) * 4..(y * w as usize + x) * 4 + 4];
        for y in 0..h as usize {
            assert_eq!(at(0, y), [255, 0, 0, 255], "the left edge, row {y}");
            assert_eq!(
                at(w as usize / 2 - 2, y),
                [255, 0, 0, 255],
                "left of the middle, row {y}"
            );
            assert_eq!(
                at(w as usize / 2 + 1, y),
                [0, 0, 255, 255],
                "right of the middle, row {y}"
            );
            assert_eq!(at(w as usize - 1, y), [0, 0, 255, 255], "the right edge, row {y}");
        }
    }

    #[test]
    fn staging_textures_have_the_shm_byte_order_with_alpha() {
        use wl_shm::Format;
        assert_eq!(shm_fourccs(Format::Xrgb8888), Some((Fourcc::Argb8888, Fourcc::Xrgb8888)));
        assert_eq!(shm_fourccs(Format::Argb8888), Some((Fourcc::Argb8888, Fourcc::Argb8888)));
        assert_eq!(shm_fourccs(Format::Xbgr8888), Some((Fourcc::Abgr8888, Fourcc::Xbgr8888)));
        assert_eq!(shm_fourccs(Format::Abgr8888), Some((Fourcc::Abgr8888, Fourcc::Abgr8888)));
        assert_eq!(shm_fourccs(Format::Rgb565), None);
        // Every format a session offers has one.
        for format in super::super::session::IMAGE_SHM_FORMATS {
            assert!(shm_fourccs(format).is_some(), "{format:?}");
        }
    }

    #[test]
    fn idle_callbacks_come_once_per_refresh() {
        let refresh = callback_interval(60_000);
        assert_eq!(refresh, Duration::from_nanos(16_666_666));
        assert_eq!(callback_interval(144_000), Duration::from_nanos(6_944_444));
        assert_eq!(callback_interval(0), refresh, "a mode without a rate counts as 60 Hz");
        assert_eq!(callback_interval(1_000_000), MIN_WINDOW_FRAME_INTERVAL, "not faster than windows are drawn");

        let start = Instant::now();
        let mut pace = CallbackPace::default();
        assert_eq!(pace.try_send(start, refresh), Ok(()), "the first ones at once");
        // Asked again at once, and again before the refresh is over: held until it is.
        let next = start + refresh;
        assert_eq!(pace.try_send(start, refresh), Err(next));
        assert_eq!(pace.try_send(start + refresh / 2, refresh), Err(next));
        assert_eq!(pace.try_send(next, refresh), Ok(()));
        // Callbacks after a delivered frame count too.
        let delivered = next + refresh * 3;
        pace.sent(delivered);
        assert_eq!(pace.try_send(delivered + refresh / 4, refresh), Err(delivered + refresh));
        assert_eq!(pace.try_send(delivered + refresh * 2, refresh), Ok(()), "long after: at once");
    }

    #[test]
    fn commits_count_only_while_windows_are_captured() {
        use smithay::reexports::wayland_server::Display;

        use crate::client::{test_client, ClientState};

        let display = Display::<Skarn>::new().unwrap();
        let (client, _stream) = test_client(&display, ClientState::default());
        let mut schedule = WindowSchedule::default();

        // No window captured: commits cost nothing.
        schedule.client_committed(&client.id());
        assert!(schedule.committed.is_empty());

        // A window session's first frame is urgent: drawn by the next pass whatever changes.
        schedule.frame_pending(SessionId(7), true);
        assert!(schedule.due.contains(&SessionId(7)));
        // From then on, commits are recorded for the pass.
        schedule.client_committed(&client.id());
        assert!(schedule.committed.contains(&client.id()));

        // A later frame waits for its window to change.
        schedule.frame_pending(SessionId(8), false);
        assert!(!schedule.due.contains(&SessionId(8)));
    }
}
