//! An upright FP16 composition cache and a single final linear-light display resolve: the
//! output's `brightness` and the night light's tint ([`super::hdr::Presentation`]).
//! The original scene is untouched, so capture consumers never see either.
//!
//! The same composed scene is what a zoomed output shows a part of ([`crate::zoom`]): the part
//! is drawn over the whole screen, with the resolve when there is one and as it is otherwise.

use super::{
    hdr::Presentation,
    render_elements::{ColorManaged, PhysicalTexture, SkarnRenderElement},
    surface::RenderFailure,
};
use crate::{
    color::OutputColorState,
    render::{VulkanRenderer, VulkanTexture},
};
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            damage::{Error as DamageError, OutputDamageTracker},
            element::{Id, RenderElementStates},
            utils::DamageBag,
            Bind, Color32F, Offscreen, Renderer,
        },
    },
    output::Output,
    utils::{Buffer, Physical, Rectangle, Scale, Size, Transform},
};

pub(super) struct Scene {
    size: Size<i32, Physical>,
    scale: f64,
    color: OutputColorState,
    presentation: Presentation,
    /// The part of the scene the last frame showed ([`crate::zoom::view`]); `None`: all of it.
    view: Option<Rectangle<f64, Physical>>,
    texture: VulkanTexture,
    tracker: OutputDamageTracker,
    damage: DamageBag<i32, Buffer>,
    id: Id,
    drawn: bool,
}

pub(super) fn compose(
    slot: &mut Option<Scene>,
    renderer: &mut VulkanRenderer,
    output: &Output,
    elements: &[SkarnRenderElement],
    clear: Color32F,
    presentation: Presentation,
    view: Option<Rectangle<f64, Physical>>,
) -> Result<(SkarnRenderElement, RenderElementStates), RenderFailure> {
    let mode = output
        .current_mode()
        .ok_or_else(|| RenderFailure::Other("output has no mode".into()))?;
    let size = output.current_transform().transform_size(mode.size);
    let scale = output.current_scale().fractional_scale();
    let color = renderer.output_color();
    let error = |e| super::surface::renderer_failure("brightness composition", &e);
    if slot.as_ref().map_or(true, |scene| {
        scene.size != size || scene.scale != scale || scene.color != color
    }) {
        let texture = renderer
            .create_buffer(Fourcc::Abgr16161616f, (size.w, size.h).into())
            .map_err(error)?;
        *slot = Some(Scene {
            size,
            scale,
            color,
            presentation,
            view,
            texture,
            tracker: OutputDamageTracker::new(size, Scale::from(scale), Transform::Normal),
            damage: DamageBag::new(8),
            id: Id::new(),
            drawn: false,
        });
    }
    let scene = slot.as_mut().expect("scene just created");
    let mut target = renderer.bind(&mut scene.texture).map_err(error)?;
    let was_drawn = std::mem::replace(&mut scene.drawn, false);
    let result = scene
        .tracker
        .render_output(
            renderer,
            &mut target,
            usize::from(was_drawn),
            elements,
            clear,
        )
        .map_err(|err| match err {
            DamageError::Rendering(err) => error(err),
            DamageError::OutputNoMode(_) => {
                RenderFailure::Other("brightness scene has no mode".into())
            }
        })?;
    scene.drawn = was_drawn;
    if let Some(damage) = result.damage {
        scene.damage.add(
            damage
                .iter()
                .map(|r| Rectangle::new((r.loc.x, r.loc.y).into(), (r.size.w, r.size.h).into())),
        );
        scene.drawn = true;
    }
    // A new resolve or a new part changes every pixel of the screen, whatever the scene did.
    if scene.presentation != presentation || scene.view != view {
        scene.presentation = presentation;
        scene.view = view;
        scene
            .damage
            .add([Rectangle::from_size((size.w, size.h).into())]);
    }
    let states = result.states;
    // Both submissions use the renderer's queue and offscreen acquire/release barriers.
    // The final pass's fence covers both; no CPU wait is necessary between passes.
    let texture = PhysicalTexture::new(
        scene.id.clone(),
        renderer.context_id(),
        scene.texture.clone(),
        Rectangle::from_size(size),
        true,
    )
    .with_damage(scene.damage.snapshot())
    .with_presentation(presentation);
    // The scene is upright with its origin at the top-left corner: its physical pixels are the
    // texture's.
    let texture = match view {
        Some(view) => texture.with_part(Rectangle::new(
            (view.loc.x, view.loc.y).into(),
            (view.size.w, view.size.h).into(),
        )),
        None => texture,
    };
    Ok((
        SkarnRenderElement::Physical(ColorManaged::passthrough(texture, &color)),
        states,
    ))
}
