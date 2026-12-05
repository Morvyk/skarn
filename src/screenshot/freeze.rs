//! Stills: each output as a screenshot takes it, rendered offscreen from the capture subsystem's
//! scene of the output (03 §4.1, SH-5…SH-7).
//!
//! A still is the output's element list, the one a capture draws, built at the output's scale in
//! its upright orientation and drawn whole into a new `Abgr8888` texture at the output's native
//! resolution, with the renderer in the *still state*: SDR, with `[screenshot] tone_mapping`'s
//! treatment of HDR-tagged surfaces (contract A18). SDR surfaces come out exactly as in any
//! capture; Skarn's overlays never appear, because they are only in the display's list. The
//! swapchain is never read.
//!
//! The editor's frozen screen (SHOT.7) also wants each output as the screen shows it, a *display
//! copy* in the output's own encoding. It is drawn from the same scene in the output's own colour
//! state (a draw's conversion depends only on the renderer's state and the element's source
//! description, SH-6), into the offscreen format that holds that state without loss (SH-7). When
//! both would hold the same pixels the still doubles as the display copy.
//!
//! Everything is submitted in the loop turn it is asked for; nothing waits on the GPU. Each scene
//! is kept until the GPU has read the client buffers it holds
//! ([`Skarn::capture_keep`](crate::state::Skarn::capture_keep)).

use std::{rc::Rc, time::SystemTime};

use skarn_ipc::ErrorCode;
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            damage::{Error as DamageError, OutputDamageTracker},
            element::Id,
            sync::SyncPoint,
            Bind, Offscreen, Renderer,
        },
    },
    output::{Output, WeakOutput},
    reexports::wayland_server::{protocol::wl_surface::WlSurface, Resource},
    utils::{Logical, Physical, Rectangle, Scale, Size, Transform},
};
use tracing::warn;

use crate::{
    backend::{
        device::OutputId,
        hdr::{OutputColor, DEFAULT_MAX_LUMINANCE},
        render_elements::{blends_linear, decoration_frame, ColorManaged, PhysicalTexture, SkarnRenderElement},
        Backend,
    },
    capture::{
        geometry::SourceGeometry,
        render::fence_fd,
        scene::{self, CaptureBlur, CapturePointer, CaptureScene},
    },
    color::{ImageDescription, OutputColorState, SdrTransfer},
    effects::context::BlurContext,
    render::{blur::working_state, VulkanError, VulkanRenderer, VulkanTexture},
    screenshot::request::ScreenshotError,
    state::Skarn,
};

/// One output as a screenshot took it: what the file gets.
#[derive(Debug)]
pub(crate) struct Still {
    #[allow(dead_code)] // The editor's canvas (SHOT.7).
    pub output: WeakOutput,
    pub name: String,
    /// In the global layout, when it was taken.
    pub area: Rectangle<i32, Logical>,
    pub scale: f64,
    /// Native resolution, upright ([`SourceGeometry::output`]).
    pub size: Size<i32, Physical>,
    /// `Abgr8888`, sRGB (tone-mapped), opaque.
    pub texture: VulkanTexture,
    /// An HDR surface was in the scene.
    pub hdr_content: bool,
    /// The output as its screen in HDR mode showed it, with `[screenshot] hdr`.
    pub hdr: Option<HdrStill>,
}

/// One output as its screen in HDR mode showed it: what a screenshot's HDR picture is made of
/// (`[screenshot] hdr`). Drawn from the still's scene in the output's own colour state, as the
/// display copy is, so every pixel of HDR content is the value the screen was sent.
#[derive(Debug, Clone)]
pub(crate) struct HdrStill {
    /// `Abgr16161616f`, PQ with BT.2020 primaries, opaque.
    pub texture: VulkanTexture,
    /// The state it was drawn in: the output's.
    pub state: OutputColorState,
}

/// One output as the screen showed it, for the frozen screen (03 §5).
#[allow(dead_code)] // The editor's frozen screen (SHOT.7).
#[derive(Debug)]
pub(crate) struct FrozenView {
    pub name: String,
    pub area: Rectangle<i32, Logical>,
    /// The display copy, or the still's texture when it doubles as one (SH-7).
    pub texture: VulkanTexture,
    /// The description of the state it was drawn in.
    pub description: ImageDescription,
    /// The canvas element's id, stable while the editor is up.
    pub id: Id,
}

/// A window's rectangles when the screen was frozen, front to back (the editor's window snap).
#[allow(dead_code)] // The editor's window snap (SHOT.7).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct FrozenWindow {
    /// Its ext-foreign-toplevel identifier, when listed.
    pub identifier: Option<String>,
    /// With Skarn's decoration (the client area without one).
    pub frame: Rectangle<i32, Logical>,
    pub client: Rectangle<i32, Logical>,
}

/// What [`Skarn::screenshot_render_stills`] made.
#[derive(Debug)]
pub(crate) struct Frozen {
    pub stills: Vec<Still>,
    /// Empty unless asked for.
    #[allow(dead_code)] // The editor's frozen screen (SHOT.7).
    pub views: Vec<FrozenView>,
    #[allow(dead_code)] // The editor's window snap (SHOT.7).
    pub windows: Vec<FrozenWindow>,
    /// When it was taken, for the file name (formatted on the worker).
    pub taken: SystemTime,
}

/// The colour state of `output` and what else is known of its colour: `None` for an output of no
/// device (it is then shown in SDR).
pub(crate) fn output_color<'a>(backend: &'a Backend, output: &Output) -> Option<&'a OutputColor> {
    let id = output.user_data().get::<OutputId>()?;
    Some(&backend.devices.get(&id.node)?.surfaces.get(&id.crtc)?.color)
}

/// The state the screen shows `color`'s output in, and the offscreen fourcc that holds it
/// without losing precision (SH-7): FP16 for HDR, 10-bit for an SDR swapchain of 10 bits (the
/// default), else 8-bit; the first of those the renderer offers, `Abgr8888` at worst.
pub(crate) fn display_target(color: &OutputColor, offscreen: &[Fourcc]) -> (OutputColorState, Fourcc) {
    let state = color.state;
    let wanted = if state.is_hdr() {
        Fourcc::Abgr16161616f
    } else if matches!(
        color.sdr_format,
        Fourcc::Abgr2101010 | Fourcc::Argb2101010 | Fourcc::Xbgr2101010 | Fourcc::Xrgb2101010
    ) {
        Fourcc::Abgr2101010
    } else {
        Fourcc::Abgr8888
    };
    let fourcc = [wanted, Fourcc::Abgr16161616f, Fourcc::Abgr8888]
        .into_iter()
        .find(|fourcc| offscreen.contains(fourcc))
        .unwrap_or(Fourcc::Abgr8888);
    (state, fourcc)
}

/// Whether the still doubles as the display copy: both would hold the same pixels (SH-7). A
/// screen with an ICC profile holds its own primaries and curve, not the still's sRGB.
pub(crate) fn shares(state: &OutputColorState, fourcc: Fourcc, hdr_content: bool) -> bool {
    !state.is_hdr()
        && state.description.is_passthrough_for(&crate::color::ImageDescription::SDR_SRGB)
        && state.sdr_transfer == SdrTransfer::Gamma22
        && !hdr_content
        && fourcc == Fourcc::Abgr8888
}

/// Draws `scene` (with the pointer iff `paint_cursors`) whole, into a new offscreen texture of
/// `fourcc` and `size`, with elements built at `scale`, in the renderer's current colour state, as
/// a mirror is drawn but from nothing (age 0). Returns the texture and the render's sync point.
pub(crate) fn render_scene_into(
    renderer: &mut VulkanRenderer,
    scene: &CaptureScene,
    paint_cursors: bool,
    fourcc: Fourcc,
    size: Size<i32, Physical>,
    scale: Scale<f64>,
) -> Result<(VulkanTexture, SyncPoint), VulkanError> {
    let mut texture = renderer.create_buffer(fourcc, (size.w, size.h).into())?;
    let sync = {
        let mut target = renderer.bind(&mut texture)?;
        let mut tracker = OutputDamageTracker::new(size, scale, Transform::Normal);
        let elements = scene.elements(paint_cursors);
        match tracker.render_output(renderer, &mut target, 0, &elements, scene.clear()) {
            Ok(result) => result.sync,
            Err(DamageError::Rendering(err)) => return Err(err),
            Err(DamageError::OutputNoMode(_)) => return Err(VulkanError::Other("a tracker without a mode".into())),
        }
    };
    Ok((texture, sync))
}

/// [`render_scene_into`] with what is translucent blended in linear light, as a screen under
/// `[general] linear_blending` blends it: the scene is drawn into an FP16 texture in the working
/// state of the renderer's colour state, and that picture is converted into the texture of
/// `fourcc`. The renderer's colour state is what it was when this returns.
pub(crate) fn render_scene_linear(
    renderer: &mut VulkanRenderer,
    scene: &CaptureScene,
    paint_cursors: bool,
    fourcc: Fourcc,
    size: Size<i32, Physical>,
    scale: Scale<f64>,
) -> Result<(VulkanTexture, SyncPoint), VulkanError> {
    let state = renderer.output_color();
    let working = working_state(&state);
    renderer.set_output_color(working);
    let light = render_scene_into(renderer, scene, paint_cursors, Fourcc::Abgr16161616f, size, scale);
    renderer.set_output_color(state);
    // Both renders are on the renderer's queue, in this order: the second one's sync point is
    // behind the first's.
    let (light, _) = light?;
    let picture = PhysicalTexture::new(Id::new(), renderer.context_id(), light, Rectangle::from_size(size), true);
    let picture = SkarnRenderElement::Physical(ColorManaged::new(picture, working.description, &state));
    super::compose::draw(renderer, size, &[picture], smithay::backend::renderer::Color32F::BLACK, fourcc)
}

/// A predicate naming the surfaces of the Wayland clients whose credentials pid is `pid` (the
/// IPC's `hide_caller`, contract A36).
pub(crate) fn client_of_pid(
    display: &smithay::reexports::wayland_server::DisplayHandle,
    pid: i32,
) -> impl Fn(&WlSurface) -> bool + '_ {
    move |surface: &WlSurface| {
        surface
            .client()
            .and_then(|client| client.get_credentials(display).ok())
            .is_some_and(|credentials| credentials.pid == pid)
    }
}

pub(crate) fn render_failed(err: impl std::fmt::Display) -> ScreenshotError {
    ScreenshotError::new(ErrorCode::RenderFailed, format!("cannot render the screenshot: {err}"))
}

impl Skarn {
    /// Renders the stills of `outputs` (the pointer in them iff `cursor`, the surfaces of the
    /// clients of `hide_pid` left out) and, with `views`, their display copies, on the primary
    /// GPU, in this loop turn. Returns once everything is submitted.
    pub(crate) fn screenshot_render_stills(
        &mut self,
        outputs: &[Output],
        cursor: bool,
        views: bool,
        hide_pid: Option<i32>,
    ) -> Result<Frozen, ScreenshotError> {
        if !self.backend.is_active() {
            return Err(ScreenshotError::new(
                ErrorCode::SessionInactive,
                "Skarn's session is not the active one (another virtual terminal has the screens)",
            ));
        }
        let taken = SystemTime::now();
        let node = self.backend.primary_node;
        let config = self.screenshot.config().clone();
        // Per output: its name, area, geometry, still state and display target.
        struct Plan {
            output: Output,
            area: Rectangle<i32, Logical>,
            geometry: SourceGeometry,
            still: OutputColorState,
            display: Option<(OutputColorState, Fourcc)>,
            /// The state of the HDR picture: the output's, when it is in HDR mode and
            /// `[screenshot] hdr` asks for the picture.
            hdr: Option<OutputColorState>,
        }
        let offscreen = match self.backend.primary_device() {
            Some(device) => device.renderer.offscreen_formats().to_vec(),
            None => return Err(render_failed("there is no GPU to render on")),
        };
        let mut plans = Vec::with_capacity(outputs.len());
        for output in outputs {
            let (Some(area), Some(mode)) = (self.space.output_geometry(output), output.current_mode()) else {
                continue;
            };
            let scale = output.current_scale().fractional_scale();
            let geometry = SourceGeometry::output(area.loc, mode.size, output.current_transform(), scale);
            let color = output_color(&self.backend, output);
            let peak = color.map_or(DEFAULT_MAX_LUMINANCE, OutputColor::display_peak);
            let still = OutputColorState {
                hdr_to_sdr: config.hdr_to_sdr(peak),
                ..OutputColorState::SDR
            };
            let display = views.then(|| match color {
                Some(color) => display_target(color, &offscreen),
                None => (OutputColorState::SDR, Fourcc::Abgr8888),
            });
            let hdr = color
                .map(|color| color.state)
                .filter(|state| config.hdr && state.is_hdr() && offscreen.contains(&Fourcc::Abgr16161616f));
            plans.push(Plan {
                output: output.clone(),
                area,
                geometry,
                still,
                display,
                hdr,
            });
        }

        let display_handle = self.display_handle.clone();
        let hidden = hide_pid.map(|pid| client_of_pid(&display_handle, pid));
        let pointer = CapturePointer {
            cursor: &self.backend.cursor,
            status: &self.cursor_status,
            location: self.pointer.current_location(),
            dnd_icon: self.dnd_icon.as_ref(),
            now: self.clock.now().into(),
        };
        let Some(device) = self.backend.devices.get_mut(&node) else {
            return Err(render_failed("there is no GPU to render on"));
        };
        let renderer = &mut device.renderer;
        let saved = renderer.output_color();
        let mut stills = Vec::with_capacity(plans.len());
        let mut frozen_views = Vec::new();
        let mut kept: Vec<(Option<std::os::fd::OwnedFd>, Rc<CaptureScene>)> = Vec::new();
        let mut failure = None;
        // A still shows the blur as the screen does. The context lives for this screenshot only: it
        // is cold, blurs once, and gives its images back when it is dropped.
        let blurring = self.effects.blur().enabled && renderer.blur_supported();
        let now = std::time::Instant::now();
        for plan in plans {
            let scale = plan.geometry.scale;
            renderer.set_output_color(plan.still);
            let mut context = BlurContext::default();
            let hidden = hidden.as_ref().map(|hidden| hidden as &dyn Fn(&WlSurface) -> bool);
            let scene = Rc::new(scene::output_scene(
                renderer,
                &plan.output,
                plan.area,
                &self.space,
                &mut self.decorations,
                &pointer,
                scale,
                hidden,
                self.panel.scene(pointer.now, true).as_mut(),
                blurring.then(|| CaptureBlur {
                    context: &mut context,
                    config: self.effects.blur(),
                }),
                // The user's own screenshot of their own screen: nothing is shielded.
                false,
            ));
            if blurring {
                scene.track(&mut context, now);
                scene.execute(&mut context, renderer, now);
            }
            let hdr_content = scene.hdr_content();
            // What the screen blends in linear light is blended so in its still and in the copy
            // the editor shows: the frames of that screen are (`[general] linear_blending`).
            let covered = crate::shell::fullscreen_window(&plan.output).is_some();
            let linear = blends_linear(self.config.general.linear_blending, hdr_content, covered, renderer);
            let render = if linear { render_scene_linear } else { render_scene_into };
            let (texture, sync) = match render(renderer, &scene, cursor, Fourcc::Abgr8888, plan.geometry.size, scale) {
                Ok(drawn) => drawn,
                Err(err) => {
                    failure = Some(render_failed(err));
                    break;
                }
            };
            kept.push((fence_fd(&sync), scene.clone()));
            let mut hdr = None;
            if let Some((state, fourcc)) = plan.display {
                // The copy is composed in the screen's working state, as its frames are, and
                // tagged with that.
                let (state, fourcc) = if linear {
                    (working_state(&state), Fourcc::Abgr16161616f)
                } else {
                    (state, fourcc)
                };
                let view = if shares(&state, fourcc, hdr_content) {
                    Ok((texture.clone(), ImageDescription::SDR_SRGB))
                } else {
                    renderer.set_output_color(state);
                    render_scene_into(renderer, &scene, cursor, fourcc, plan.geometry.size, scale).map(
                        |(view, sync)| {
                            kept.push((fence_fd(&sync), scene.clone()));
                            (view, state.description)
                        },
                    )
                };
                match view {
                    Ok((texture, description)) => {
                        // The display copy of a screen in HDR mode is its HDR picture.
                        if plan.hdr == Some(state) && fourcc == Fourcc::Abgr16161616f {
                            hdr = Some(HdrStill {
                                texture: texture.clone(),
                                state,
                            });
                        }
                        frozen_views.push(FrozenView {
                            name: plan.output.name(),
                            area: plan.area,
                            texture,
                            description,
                            id: Id::new(),
                        })
                    }
                    Err(err) => {
                        failure = Some(render_failed(err));
                        break;
                    }
                }
            }
            if let (None, Some(state)) = (&hdr, plan.hdr) {
                renderer.set_output_color(state);
                match render_scene_into(renderer, &scene, cursor, Fourcc::Abgr16161616f, plan.geometry.size, scale) {
                    Ok((texture, sync)) => {
                        kept.push((fence_fd(&sync), scene.clone()));
                        hdr = Some(HdrStill { texture, state });
                    }
                    // The HDR picture is an extra: without it the screenshot is as without the key.
                    Err(err) => warn!(output = plan.output.name(), "cannot render the screenshot's HDR picture: {err}"),
                }
            }
            stills.push(Still {
                output: plan.output.downgrade(),
                name: plan.output.name(),
                area: plan.area,
                scale: scale.x,
                size: plan.geometry.size,
                texture,
                hdr_content,
                hdr,
            });
        }
        renderer.set_output_color(saved);
        // The client buffers the scenes hold are released only once the GPU has read them.
        for (fence, scene) in kept {
            self.capture_keep(fence, &scene);
        }
        if let Some(failure) = failure {
            warn!("{}", failure.message);
            return Err(failure);
        }
        let windows = if views { self.frozen_windows() } else { Vec::new() };
        Ok(Frozen {
            stills,
            views: frozen_views,
            windows,
            taken,
        })
    }

    /// Every window's rectangles, front to back.
    pub(crate) fn frozen_windows(&self) -> Vec<FrozenWindow> {
        self.space
            .elements()
            .rev()
            .filter_map(|window| {
                let client = self.space.element_geometry(window)?;
                let frame = decoration_frame(&self.decorations, &self.space, window).map_or(client, |(rect, _)| rect);
                let identifier = self
                    .capture
                    .toplevels()
                    .find(|info| info.window == window)
                    .map(|info| info.identifier.to_string());
                Some(FrozenWindow {
                    identifier,
                    frame,
                    client,
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_still_doubles_as_the_display_copy_only_when_they_are_the_same() {
        let sdr = OutputColorState::SDR;
        assert!(shares(&sdr, Fourcc::Abgr8888, false));
        assert!(
            !shares(&sdr, Fourcc::Abgr8888, true),
            "HDR content is rolled off in the still"
        );
        assert!(
            !shares(&sdr, Fourcc::Abgr2101010, false),
            "10 bits show more than the still"
        );
        let srgb = OutputColorState {
            sdr_transfer: SdrTransfer::Srgb,
            ..sdr
        };
        assert!(!shares(&srgb, Fourcc::Abgr8888, false));
        let hdr = OutputColorState::hdr(None, None, None, 203.0, SdrTransfer::Gamma22);
        assert!(!shares(&hdr, Fourcc::Abgr8888, false));
        // A screen with an ICC profile holds the monitor's own primaries and curve.
        for (primaries, transfer) in [
            (crate::color::Primaries::DISPLAY_P3, crate::color::TransferFunction::Srgb),
            (crate::color::Primaries::SRGB, crate::color::TransferFunction::Power(2.35)),
        ] {
            let profiled = OutputColorState {
                description: crate::color::ImageDescription {
                    primaries,
                    transfer,
                    ..crate::color::ImageDescription::SDR_SRGB
                },
                ..sdr
            };
            assert!(!shares(&profiled, Fourcc::Abgr8888, false), "the still is sRGB, the screen is not");
        }
    }
}
