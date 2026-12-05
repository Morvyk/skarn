//! The picture of an output for the outputs that mirror it, and a mirror's frame
//! ([`crate::mirror`]).
//!
//! An output that is mirrored keeps what it shows in a texture of its own, the [`Picture`]: its
//! element list, the pointer and Skarn's overlays included, drawn once more into an upright
//! image in the output's own encoding, damage only. The output's frame is not touched by this:
//! it is composed, scanned out and resolved as if nothing mirrored it, and the picture is what
//! it showed before its brightness and the night light, which are the display's.
//!
//! A mirror's frame is that picture, fitted into the mirror's screen over black
//! ([`crate::mirror::fit`]) and tagged with the encoding it was drawn in, so the renderer
//! converts it to the mirror's own like any content: an HDR picture on an SDR mirror is brought
//! into its range, on an HDR one it goes out as it is, and an SDR picture on an HDR mirror is
//! mapped by the mirror's SDR settings. The mirror's brightness and night light apply to it.
//!
//! While the session is locked a mirror shows a picture of the lock or nothing
//! ([`Skarn::render_mirror_surface`]), and tells which lock its frames showed as every output
//! does, so `locked` waits for it too.

use smithay::{
    backend::renderer::{
        damage::{Error as DamageError, OutputDamageTracker},
        utils::{DamageBag, DamageSnapshot},
        Bind, Color32F, Offscreen, Renderer,
    },
    utils::{Buffer, Physical, Rectangle, Size},
};

use super::*;
use crate::{
    backend::{
        hdr::Presentation,
        render_elements::{ColorManaged, PhysicalTexture},
    },
    render::{VulkanError, VulkanTexture},
};

/// What an output shows, for the outputs that mirror it (see the module documentation).
pub(super) struct Picture {
    /// The output's size in pixels, upright.
    size: Size<i32, Physical>,
    /// The scale its elements are built at.
    scale: f64,
    /// The encoding it is drawn in: the output's.
    color: OutputColorState,
    texture: VulkanTexture,
    tracker: OutputDamageTracker,
    /// The damage of its updates, which a mirror's element carries.
    damage: DamageBag<i32, Buffer>,
    id: Id,
    /// Whether it holds a frame.
    drawn: bool,
    /// Whether the frame it holds shows real HDR content.
    hdr_content: bool,
    /// The lock the frame it holds shows ([`OutputContent::lock`]).
    lock: Option<(u64, bool)>,
    /// The part of it the output shows, when it is zoomed ([`crate::zoom::view`]).
    view: Option<Rectangle<f64, Physical>>,
}

/// What a frame says of itself, which goes with the picture of it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Told {
    /// Whether it shows real HDR content.
    pub(super) hdr_content: bool,
    /// The lock it shows ([`OutputContent::lock`]).
    pub(super) lock: Option<(u64, bool)>,
    /// The part of it the output shows, when it is zoomed ([`crate::zoom::view`]).
    pub(super) view: Option<Rectangle<f64, Physical>>,
}

/// A [`Picture`] as a mirror draws it.
pub(super) struct Shown {
    id: Id,
    texture: VulkanTexture,
    size: Size<i32, Physical>,
    damage: DamageSnapshot<i32, Buffer>,
    /// The encoding of its pixels.
    description: ImageDescription,
    hdr_content: bool,
    pub(super) lock: Option<(u64, bool)>,
    /// The part of it to show: what the output it is of shows of it.
    view: Option<Rectangle<f64, Physical>>,
}

/// The format of a picture drawn in `color`: what an SDR framebuffer holds fits in 8 bits, a PQ
/// one needs more (FP16, as the HDR framebuffers are; 8 bits where the device cannot draw that).
fn picture_format(renderer: &VulkanRenderer, color: &OutputColorState) -> Fourcc {
    if color.is_hdr() && renderer.offscreen_formats().contains(&Fourcc::Abgr16161616f) {
        Fourcc::Abgr16161616f
    } else {
        Fourcc::Argb8888
    }
}

impl Picture {
    /// Brings the picture in `slot` up to date with `elements` on `clear`, the list the output
    /// `output` shows in `color` (which the renderer is set to), making it first when there is
    /// none for that size, scale and encoding. `told` is what the frame says of itself. Returns
    /// whether it changed. A picture that failed is dropped: the next frame makes it again.
    pub(super) fn update(
        slot: &mut Option<Picture>,
        renderer: &mut VulkanRenderer,
        output: &Output,
        color: OutputColorState,
        elements: &[SkarnRenderElement],
        clear: Color32F,
        told: Told,
    ) -> Result<bool, VulkanError> {
        let Some(mode) = output.current_mode() else {
            *slot = None;
            return Ok(false);
        };
        let size = output.current_transform().transform_size(mode.size);
        let scale = output.current_scale().fractional_scale();
        if !slot
            .as_ref()
            .is_some_and(|picture| picture.size == size && picture.scale == scale && picture.color == color)
        {
            *slot = None;
            let format = picture_format(renderer, &color);
            let texture = renderer.create_buffer(format, (size.w, size.h).into())?;
            debug!(output = output.name(), ?size, ?format, "the picture its mirrors show");
            *slot = Some(Picture {
                size,
                scale,
                color,
                texture,
                tracker: OutputDamageTracker::new(size, Scale::from(scale), Transform::Normal),
                damage: DamageBag::new(crate::capture::views::DAMAGE_HISTORY),
                id: Id::new(),
                drawn: false,
                hdr_content: false,
                lock: None,
                view: None,
            });
        }
        let picture = slot.as_mut().expect("the picture was just made");
        renderer.set_output_color(color);
        let age = usize::from(picture.drawn);
        let tracker = &mut picture.tracker;
        let rendered = renderer.bind(&mut picture.texture).and_then(|mut target| {
            match tracker.render_output(renderer, &mut target, age, elements, clear) {
                Ok(result) => Ok(result.damage.map(|damage| damage.to_vec())),
                Err(DamageError::Rendering(err)) => Err(err),
                Err(DamageError::OutputNoMode(_)) => Err(VulkanError::Other("the picture's tracker has no mode".into())),
            }
        });
        let damage = match rendered {
            Ok(damage) => damage,
            Err(err) => {
                *slot = None;
                return Err(err);
            }
        };
        // What the frame says of itself goes with the picture, drawn anew or not.
        let held = Told {
            hdr_content: picture.hdr_content,
            lock: picture.lock,
            view: picture.view,
        };
        let mut changed = told != held;
        (picture.hdr_content, picture.lock, picture.view) = (told.hdr_content, told.lock, told.view);
        if let Some(damage) = damage {
            // Upright, its origin at the top-left corner: the tracker's physical coordinates are
            // the texture's pixels.
            picture.damage.add(
                damage
                    .iter()
                    .map(|rect| Rectangle::new((rect.loc.x, rect.loc.y).into(), (rect.size.w, rect.size.h).into())),
            );
            picture.drawn = true;
            changed = true;
        }
        Ok(changed)
    }

    /// The picture as a mirror draws it now; `None` until it holds a frame.
    pub(super) fn shown(&self) -> Option<Shown> {
        self.drawn.then(|| Shown {
            id: self.id.clone(),
            texture: self.texture.clone(),
            size: self.size,
            damage: self.damage.snapshot(),
            description: self.color.description,
            hdr_content: self.hdr_content,
            lock: self.lock,
            view: self.view,
        })
    }
}

/// What a mirror's last frame was drawn with, where a change of it is nothing the damage of the
/// picture tells: the frame after one is drawn whole.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Drawn {
    presentation: Presentation,
    lock: Option<(u64, bool)>,
    /// Whether there was a picture to show.
    picture: bool,
    /// The part of the picture that was shown.
    view: Option<Rectangle<f64, Physical>>,
}

/// Draws the frame of the mirror `surface`: `shown` fitted into its screen over black, or black
/// alone. Returns whether a frame was queued. `renderer` is the one Skarn composes with, which
/// drew the picture; `presenter` the renderer of the mirror's own GPU where that is another
/// ([`crate::backend::transfer`]).
pub(super) fn render_mirror_frame(
    surface: &mut SurfaceData,
    renderer: &mut VulkanRenderer,
    presenter: Option<&mut VulkanRenderer>,
    shown: Option<Shown>,
) -> Result<bool, RenderFailure> {
    let _ = renderer.take_times();
    let output = surface.output.clone();
    let color_state = surface.color.state;
    renderer.set_output_color(color_state);
    let mode = output
        .current_mode()
        .ok_or_else(|| RenderFailure::Other("the mirror has no mode".into()))?;
    let screen = output.current_transform().transform_size(mode.size);
    let hdr_content = shown.as_ref().is_some_and(|shown| shown.hdr_content);
    let lock = shown.as_ref().and_then(|shown| shown.lock);
    // The mirror's own display resolve: its brightness, and the night light unless the picture
    // holds real HDR content that is to stay exact.
    let presentation = surface.color.presentation(hdr_content);
    let drawn = Drawn {
        presentation,
        lock,
        picture: shown.is_some(),
        view: shown.as_ref().and_then(|shown| shown.view),
    };
    if surface.mirror_drawn != Some(drawn) {
        surface.sink.reset_buffers();
    }
    let mut elements: Vec<SkarnRenderElement> = Vec::new();
    if let Some(shown) = shown {
        let rect = crate::mirror::fit(shown.size, screen);
        let texture = PhysicalTexture::new(shown.id, renderer.context_id(), shown.texture, rect, true)
            .with_damage(shown.damage)
            .with_presentation(presentation);
        // What a zoomed output shows of its picture is what its mirror shows of it.
        let texture = match shown.view {
            Some(view) => texture.with_part(Rectangle::new(
                (view.loc.x, view.loc.y).into(),
                (view.size.w, view.size.h).into(),
            )),
            None => texture,
        };
        elements.push(SkarnRenderElement::Physical(ColorManaged::new(texture, shown.description, &color_state)));
    }
    // Nothing of a mirror is scanned out directly: its one element is a picture to be converted.
    let flags = frame_flags(true, FrameFlags::empty(), color_state.is_hdr());
    let black = Color32F::new(0.0, 0.0, 0.0, 1.0);
    let SinkFrame { rendered, .. } =
        surface
            .sink
            .render_frame(renderer, presenter, &elements, black, flags, &mut surface.primary_commit)?;
    surface.color.hdr_content = hdr_content;
    if rendered {
        surface.sink.queue_frame(FrameUserData {
            presentation_feedback: None,
            elements,
        })?;
        surface.mirror_drawn = Some(drawn);
        surface.pending_frame = true;
        surface.rates.queued(std::time::Instant::now());
        // Which lock the frame shows, for `locked` once it is on screen.
        surface.lock_queued = lock;
    }
    Ok(rendered)
}

impl Skarn {
    /// Whether some output mirrors the output `name`.
    pub(super) fn is_mirrored(&self, name: &str) -> bool {
        self.backend
            .devices
            .values()
            .flat_map(|device| device.surfaces.values())
            .any(|surface| surface.mirror.as_deref() == Some(name))
    }

    /// The render of a mirror, in place of [`Skarn::render_surface`]'s for a screen: the picture
    /// of `source` as it is now, or black while there is none (the source has not drawn one yet,
    /// or is gone and this output is about to be a screen again). While the session is locked
    /// only a picture of the lock is shown.
    pub(super) fn render_mirror_surface(
        &mut self,
        node: DrmNode,
        crtc: crtc::Handle,
        output: &Output,
        source: &str,
        frame_target: Time<Monotonic>,
    ) {
        let locked = self.lock_generation();
        let shown = self
            .backend
            .devices
            .values()
            .flat_map(|device| device.surfaces.values())
            .find(|surface| surface.mirror.is_none() && surface.output.name() == source)
            .and_then(|surface| surface.picture.as_ref())
            .and_then(Picture::shown)
            .filter(|shown| match locked {
                Some(generation) => shown.lock.is_some_and(|(of, _)| of >= generation),
                None => true,
            });
        let primary = self.backend.primary_node;
        let Some((device, composer)) = crate::backend::device_and_composer(&mut self.backend.devices, primary, node)
        else {
            return;
        };
        let Some(surface) = device.surfaces.get_mut(&crtc) else {
            return;
        };
        if surface.pending_frame {
            // A page flip is still in flight; the vblank handler schedules the next render.
            surface.needs_repaint = true;
            return;
        }
        let (renderer, presenter) = match composer {
            Some(composer) => (composer, Some(&mut device.renderer)),
            None => (&mut device.renderer, None),
        };
        let result = render_mirror_frame(surface, renderer, presenter, shown);
        let frame_duration = frame_duration(output);
        match result {
            Ok(rendered) => {
                surface.consecutive_errors = 0;
                trace!(output = output.name(), source, rendered, "mirror rendered");
                if rendered {
                    // A headless output has no vblank: a timer stands in for it.
                    self.arm_headless_frame_timer(node, crtc, frame_target, frame_duration);
                }
                self.update_auto_hdr(node, crtc);
            }
            Err(failure) => self.render_failed(node, crtc, output, failure, frame_duration),
        }
    }

    /// Asks the mirrors of the output `name` for a frame: its picture changed.
    pub(super) fn schedule_repaint_mirrors(&mut self, name: &str) {
        let mirrors: Vec<Output> = self
            .backend
            .devices
            .values()
            .flat_map(|device| device.surfaces.values())
            .filter(|surface| surface.mirror.as_deref() == Some(name))
            .map(|surface| surface.output.clone())
            .collect();
        for mirror in mirrors {
            self.schedule_repaint_output(&mirror);
        }
    }
}
