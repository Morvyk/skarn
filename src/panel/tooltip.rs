//! The bar's tooltips (UX §1.3, 02 §7.6, L24, L27): the host decides when one is due, the
//! component whose widget it is says what it reads, and the panel shows it.
//!
//! The pointer rested for 500 ms on a widget whose hit asked for a tooltip, and no button went
//! down since: [`ShellHost::tooltip`](super::host::ShellHost::tooltip) names it. If its component
//! has a text for it ([`Component::tooltip`](super::component::Component::tooltip)), a tooltip
//! surface opens 5 px from the widget, on the side away from the output's edge the bar is along
//! (above a bar along the bottom; [`SurfaceSpec::tooltip`]), sized with `tooltip_size` and
//! drawn with `tooltip`; it takes neither the pointer nor the keyboard, and belongs to the bar (it
//! closes with it). It closes when the host no longer names the widget (the pointer left, a button
//! went down) and while the widget's popup is open. Its text follows the wall clock (the clock's
//! seconds) and whatever else the component shows in it.

use std::{sync::Arc, time::Duration};

use super::{
    component::{OpenTooltip, UiSurface},
    host::{Edge, SurfaceSpec},
};
use crate::{state::Skarn, ui::kit::RichText};

impl Skarn {
    /// Opens, changes or closes the tooltip as the host's hover timing and the components say
    /// (see the module documentation).
    pub(crate) fn panel_tooltip_refresh(&mut self) {
        let wanted = self.panel_tooltip_wanted();
        let now: Duration = self.clock.now().into();
        let panel = &mut self.panel;
        let (ui, host) = (&mut panel.ui, &mut panel.host);
        if let (Some(open), Some((owner, output, text, wants))) = (ui.tooltip.as_mut(), wanted.as_ref()) {
            if open.owner == *owner && open.output == *output {
                // The same widget's: only its text (a clock's seconds) may have moved on.
                if open.text.to_plain() != *text || open.wants != *wants {
                    open.text = Arc::new(RichText::plain(text.clone()));
                    open.wants = *wants;
                    let id = open.id;
                    ui.bump(host, id);
                }
                return;
            }
        }
        if let Some(open) = ui.tooltip.take() {
            host.close(open.id);
            ui.forget(open.id);
        }
        let Some((owner, output, text, wants)) = wanted else {
            return;
        };
        let Some(anchor) = host.widget_rect(owner.0, owner.1) else {
            return;
        };
        // Only the bar's widgets have tooltips: away from the edge the bar is along.
        let edge = Edge::away_from(panel.theme.bar_edge);
        let id = host.open(SurfaceSpec::tooltip(&output, anchor, owner.0, edge), now);
        ui.surfaces.insert(id, UiSurface::Tooltip);
        ui.tooltip = Some(OpenTooltip {
            id,
            output,
            owner,
            text: Arc::new(RichText::plain(text)),
            wants,
        });
    }

    /// The tooltip the host names, if its component has a text for it and its popup is not open:
    /// its widget, its output, its text and what it shows of the wall clock.
    #[allow(clippy::type_complexity)]
    fn panel_tooltip_wanted(
        &self,
    ) -> Option<(
        (crate::panel::host::ShellId, crate::ui::kit::WidgetId),
        String,
        String,
        crate::panel::host::WallWants,
    )> {
        let (surface, widget) = self.panel.host.tooltip()?;
        let ui = &self.panel.ui;
        let Some(UiSurface::Bar(output)) = ui.surfaces.get(&surface) else {
            return None;
        };
        let open = ui.open_button(surface);
        if open == Some(widget) {
            return None;
        }
        let cx = ui.world.cx(output, open);
        let component = &ui.components[ui.owner_of(widget)?];
        let text = component.tooltip(&cx, widget).filter(|text| !text.trim().is_empty())?;
        let wants = component.tooltip_wants(&cx, widget);
        Some(((surface, widget), output.clone(), text, wants))
    }
}
