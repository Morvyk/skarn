//! Nonmodal output labels, using the existing CPU UI-kit painter and SDR colour conversion.
//! These are overlays, excluded from capture, without input regions or keyboard ownership.
use super::kit::{
    inset,
    paint::{NoThumbnails, Painter},
    rect, widget_id, Align, Frame, TextStyle, Theme,
};
use crate::{
    backend::render_elements::SkarnRenderElement, color::OutputColorState, decor::Decorations,
    ipc::ConnId, render::VulkanRenderer, state::Skarn,
};
use smithay::{
    output::Output,
    reexports::calloop::{
        timer::{TimeoutAction, Timer},
        RegistrationToken,
    },
    utils::{Logical, Point, Scale},
};
use std::{collections::HashMap, time::Duration};

#[derive(Default)]
struct Label {
    key: Option<(u64, i32, i32, u64)>,
    frame: Frame,
    origin: Point<i32, Logical>,
    painter: Painter,
}
#[derive(Default)]
pub(crate) struct Identify {
    pub owner: Option<ConnId>,
    timer: Option<RegistrationToken>,
    labels: HashMap<String, Label>,
}
impl Identify {
    pub(crate) fn elements(
        &mut self,
        output: &Output,
        renderer: &mut VulkanRenderer,
        deco: &mut Decorations,
        scale: Scale<f64>,
        color: &OutputColorState,
    ) -> Vec<SkarnRenderElement> {
        if self.owner.is_none() {
            return Vec::new();
        }
        let Some((host, _)) = super::output_logical(output) else {
            return Vec::new();
        };
        let label = self.labels.entry(output.name()).or_default();
        let key = (deco.generation(), host.w, host.h, scale.x.to_bits());
        if label.key != Some(key) {
            let theme = Theme::new(deco.config(), key.0);
            let (w, h) = ((host.w - 32).clamp(1, 420), (host.h - 32).clamp(1, 120));
            let id = widget_id("identify-output");
            let mut frame = Frame::new((w, h).into());
            frame.fill((id, 0), frame.bounds(), theme.outline, [12.0; 4]);
            frame.fill((id, 1), inset(frame.bounds(), 2), theme.card, [10.0; 4]);
            let mut font = theme.font(TextStyle::Heading);
            font.size = 32.0;
            frame.text(
                (id, 2),
                rect(16, 16, (w - 32).max(1), (h - 32).max(1)),
                &output.name(),
                font,
                theme.text,
                Align::Centre,
            );
            label.frame = frame;
            label.origin = ((host.w - w) / 2, (host.h - h) / 2).into();
            label.key = Some(key);
        }
        label.painter.elements(
            &label.frame,
            label.origin,
            scale,
            renderer,
            deco,
            &NoThumbnails,
            color,
        )
    }
}
impl Skarn {
    pub(crate) fn identify_outputs(
        &mut self,
        owner: ConnId,
    ) -> Result<serde_json::Value, skarn_ipc::ErrorBody> {
        if self.is_locked() {
            return Err(skarn_ipc::ErrorBody::new(
                skarn_ipc::ErrorCode::Busy,
                "unlock before identifying monitors",
            ));
        }
        self.clear_identify();
        let token = self
            .handle
            .insert_source(
                Timer::from_duration(Duration::from_secs(3)),
                |_, _, state| {
                    state.ui.identify.timer = None;
                    state.clear_identify();
                    TimeoutAction::Drop
                },
            )
            .map_err(|e| {
                skarn_ipc::ErrorBody::new(skarn_ipc::ErrorCode::InternalError, e.to_string())
            })?;
        self.ui.identify.owner = Some(owner);
        self.ui.identify.timer = Some(token);
        self.schedule_repaint_all();
        Ok(serde_json::json!({}))
    }
    pub(crate) fn clear_identify(&mut self) {
        if let Some(token) = self.ui.identify.timer.take() {
            self.handle.remove(token);
        }
        if self.ui.identify.owner.take().is_some() {
            self.ui.identify.labels.clear();
            self.schedule_repaint_all();
        }
    }
}
