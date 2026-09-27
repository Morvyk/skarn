//! The bands in the scene (02 §11): what the host's surfaces add to an output's element list,
//! for the display and for captures.
//!
//! [`ShellScene`] is the host, the source and the theme borrowed for one element list.
//! `output_elements_except` (`src/backend/render_elements.rs`) asks it for each band where the
//! band goes: the popup band in front of the overlay layer (and over a fullscreen window while a
//! popup is open there), the toast band between the overlay and the top layer, the bar band in
//! front of the windows, the wallpaper band at the back. The secure band is asked for by the
//! overlays (`src/backend/overlay.rs`), which captures never contain, and while the session is
//! locked the scene's lock branch returns before any other band (A10, L3).
//!
//! # Painting
//!
//! A surface is laid out when anything it is laid out from changed ([`ShellHost`]'s layout key)
//! and painted by its painter for the scale the list is drawn at ([`PainterSet`]): the display's,
//! or a capture's. The painter keeps every element whose content did not change, so an idle
//! surface damages nothing, and an open transition is its opacity and offset (no layout).
//!
//! # After a display frame
//!
//! A display list (not a capture) records, per output, the earliest instant a visible surface
//! wants a frame at (a transition running, a picture on its way, its source's `next_change`),
//! which the idle branch of the render loop folds into its timer (02 §10.2), whether a
//! secure-band surface was in it (A10), and the panel's elements, whose change from the last
//! frame is the frame's panel damage (`panel-stats`' `last_damage`, A30).
//!
//! [`PainterSet`]: crate::ui::kit::paint::PainterSet

use std::time::Duration;

use smithay::{
    backend::renderer::element::Element,
    output::Output,
    utils::{Logical, Physical, Point, Rectangle, Scale},
};

use super::{Band, Drawn, OutputView, ShellHost, ShellId, ShellSource};
use crate::{
    backend::render_elements::SkarnRenderElement,
    color::OutputColorState,
    decor::Decorations,
    panel::{stats::PanelStats, theme::PanelTheme, Panel},
    render::VulkanRenderer,
    ui::kit::{
        paint::{PaintCx, ThumbImage, ThumbSource},
        ThumbKey,
    },
};

/// The host borrowed for one element list (see the module documentation).
pub struct ShellScene<'a> {
    host: &'a mut ShellHost,
    source: &'a dyn ShellSource,
    theme: &'a PanelTheme,
    stats: &'a mut PanelStats,
    /// The monotonic time of the list.
    now: Duration,
    /// A capture's list: no thumbnails, nothing recorded for the display.
    capture: bool,
}

impl std::fmt::Debug for ShellScene<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShellScene")
            .field("now", &self.now)
            .field("capture", &self.capture)
            .finish_non_exhaustive()
    }
}

impl Panel {
    /// The panel's part of an element list built at monotonic time `now` (`capture`: for a
    /// capture); `None` while the host has no surface, so the list is S1's.
    pub fn scene(&mut self, now: Duration, capture: bool) -> Option<ShellScene<'_>> {
        if self.host.is_empty() {
            return None;
        }
        let source = super::super::source(&self.stand_in);
        Some(ShellScene {
            host: &mut self.host,
            source,
            theme: &self.theme,
            stats: &mut self.stats,
            now,
            capture,
        })
    }

    /// A display frame of `output` was drawn (`rendered`: something changed and it was queued):
    /// its panel damage becomes `last_damage` and it counts in `frames` (A30).
    pub fn frame_done(&mut self, output: &str, rendered: bool) {
        self.host.finish_frame(output, rendered, &mut self.stats);
    }
}

impl OutputView {
    /// What `output`, which is being drawn (so it is lit), shows.
    pub fn drawn(output: &Output) -> OutputView {
        OutputView {
            lit: true,
            fullscreen: crate::shell::fullscreen_window(output).is_some(),
            locked: crate::lock::lock_view(output).is_some(),
        }
    }
}

impl ShellScene<'_> {
    /// Before `output`'s list: records what it is and shows, and for the display starts its
    /// frame's record and goes on with the image uploads a frame without damage left (L9).
    pub fn begin(&mut self, output: &Output, renderer: &mut VulkanRenderer, deco: &mut Decorations) {
        let Some((size, scale)) = crate::ui::output_logical(output) else {
            return;
        };
        let name = output.name();
        self.host.set_output(&name, size, scale, OutputView::drawn(output));
        if self.capture {
            return;
        }
        let frames = self.host.frames.entry(name).or_default();
        frames.current.clear();
        frames.wish = None;
        frames.secure = false;
        frames.scale = scale;
        deco.images_mut().begin_frame(renderer);
    }

    /// After `output`'s list: the uploads asked for ahead of drawing go on within the frame's
    /// budget, and another frame is wanted while any is unfinished.
    pub fn end(&mut self, output: &Output, renderer: &mut VulkanRenderer, deco: &mut Decorations) {
        if self.capture {
            return;
        }
        if deco.images_mut().upload_wanted(renderer) {
            self.wish(&output.name(), self.now);
        }
    }

    /// Whether a popup is open on `output` (the fullscreen branch draws the popup band then).
    pub fn has_popup(&self, output: &Output) -> bool {
        self.host.is_open(Band::Popup, Some(&output.name()))
    }

    /// `band`'s elements on `output`, front to back, drawn at `scale` for `output_color`;
    /// nothing when the band does not show there.
    pub fn band(
        &mut self,
        band: Band,
        output: &Output,
        renderer: &mut VulkanRenderer,
        deco: &mut Decorations,
        scale: Scale<f64>,
        output_color: &OutputColorState,
    ) -> Vec<SkarnRenderElement> {
        let name = output.name();
        if !self.host.visible(&name).band(band) {
            return Vec::new();
        }
        let stack = self.host.stack(band, &name);
        let mut elements = Vec::new();
        for id in stack.iter().rev() {
            elements.extend(self.paint(*id, &name, renderer, deco, scale, output_color));
        }
        if !self.capture {
            if let Some(frames) = self.host.frames.get_mut(&name) {
                frames.current.extend(elements.iter().map(|element| Drawn {
                    id: element.id().clone(),
                    commit: element.current_commit(),
                    geometry: element.geometry(scale),
                }));
                if band == Band::Secure && !stack.is_empty() {
                    frames.secure = true;
                }
            }
        }
        elements
    }

    /// `id`'s elements, laid out first if needed.
    fn paint(
        &mut self,
        id: ShellId,
        output: &str,
        renderer: &mut VulkanRenderer,
        deco: &mut Decorations,
        scale: Scale<f64>,
        output_color: &OutputColorState,
    ) -> Vec<SkarnRenderElement> {
        let (now, capture, source) = (self.now, self.capture, self.source);
        if !self.host.ensure_layout(id, source, deco, self.theme, now, self.stats) {
            return Vec::new();
        }
        let Some(surface) = self.host.surfaces.get_mut(&id) else {
            return Vec::new();
        };
        let (Some(laid), Some(rect)) = (surface.laid.as_ref(), surface.rect) else {
            return Vec::new();
        };
        let since = now.saturating_sub(surface.opened);
        let step = surface.spec.animation.map(|transition| transition.at(since));
        let animating = surface.spec.animation.is_some_and(|transition| !transition.done(since));
        let thumbs = Thumbs { source, capture };
        let painter = surface.painters.painter(scale.x, now);
        let mut cx = PaintCx {
            origin: rect.loc,
            offset: step.map_or(Point::default(), |step| {
                Point::from((f64::from(step.offset.0), f64::from(step.offset.1)))
            }),
            opacity: step.map_or(1.0, |step| step.opacity),
            scale,
            renderer,
            deco,
            thumbs: &thumbs,
            output_color,
        };
        let elements = painter.paint(&laid.frame, &mut cx);
        let pending = painter.pending();
        let painted = (laid.serial, (scale.x * 1000.0).round() as u32);
        if surface.painted != Some(painted) {
            // A new frame, or a scale this surface was not painted at: its textures are made.
            surface.painted = Some(painted);
            self.stats.rasters += 1;
        }
        if capture {
            return elements;
        }
        // Only a later instant: one that passed would lay the surface out on every frame.
        let next = source.next_change(id, now, scale.x).filter(|next| *next > now);
        surface.due = next;
        if animating || pending {
            self.wish(output, now);
        }
        if let Some(next) = next {
            self.wish(output, next);
        }
        elements
    }

    /// `output` wants a frame at `at`.
    fn wish(&mut self, output: &str, at: Duration) {
        if let Some(frames) = self.host.frames.get_mut(output) {
            frames.wish = Some(frames.wish.map_or(at, |wish| wish.min(at)));
        }
    }
}

impl ShellHost {
    /// Ends `output`'s display frame (`rendered`: it was queued): the change of its panel elements
    /// from the last frame is the frame's panel damage, noted in `stats` with the frame.
    pub(crate) fn finish_frame(&mut self, output: &str, rendered: bool, stats: &mut PanelStats) {
        let shows = self.surfaces.values().any(|surface| surface.spec.output == output);
        let Some(frames) = self.frames.get_mut(output) else {
            return;
        };
        let damage = damage_between(&frames.last, &frames.current);
        frames.last = std::mem::take(&mut frames.current);
        if rendered && shows {
            let scale = Scale::from(frames.scale.max(0.1));
            let logical: Vec<Rectangle<i32, Logical>> = damage
                .iter()
                .map(|rect| rect.to_f64().to_logical(scale).to_i32_round())
                .collect();
            stats.note_frame(output, &logical);
        }
    }
}

/// What changed from `last` to `current` (elements of two frames): where an element appeared,
/// went, moved or changed its content.
fn damage_between(last: &[Drawn], current: &[Drawn]) -> Vec<Rectangle<i32, Physical>> {
    let mut damage = Vec::new();
    for drawn in current {
        match last.iter().find(|before| before.id == drawn.id) {
            Some(before) if before.commit == drawn.commit && before.geometry == drawn.geometry => {}
            Some(before) => {
                damage.push(drawn.geometry);
                if before.geometry != drawn.geometry {
                    damage.push(before.geometry);
                }
            }
            None => damage.push(drawn.geometry),
        }
    }
    for before in last {
        if !current.iter().any(|drawn| drawn.id == before.id) {
            damage.push(before.geometry);
        }
    }
    damage.retain(|rect| !rect.is_empty());
    damage.dedup();
    damage
}

/// The pictures of a surface's thumbnails: its source's, none in a capture (a picture of an
/// output inside that output's capture would show itself a frame late, 02 §11.3).
struct Thumbs<'a> {
    source: &'a dyn ShellSource,
    capture: bool,
}

impl ThumbSource for Thumbs<'_> {
    fn thumbnail(&self, key: ThumbKey) -> Option<ThumbImage<'_>> {
        if self.capture {
            return None;
        }
        self.source.thumbnail(key)
    }
}

#[cfg(test)]
mod tests {
    use smithay::backend::renderer::{element::Id, utils::CommitCounter};

    use super::*;

    fn drawn(id: &Id, commit: CommitCounter, x: i32) -> Drawn {
        Drawn {
            id: id.clone(),
            commit,
            geometry: Rectangle::new((x, 0).into(), (10, 10).into()),
        }
    }

    #[test]
    fn panel_damage_is_what_changed_between_two_frames() {
        let (a, b, c) = (Id::new(), Id::new(), Id::new());
        let mut changed = CommitCounter::default();
        let same = changed;
        changed.increment();
        let last = vec![drawn(&a, same, 0), drawn(&b, same, 20), drawn(&c, same, 40)];
        // Nothing changed: no damage.
        assert!(damage_between(&last, &last).is_empty());
        // `a` changed its content, `b` moved, `c` went, `d` came.
        let d = Id::new();
        let current = vec![drawn(&a, changed, 0), drawn(&b, same, 30), drawn(&d, same, 60)];
        let rects: Vec<i32> = damage_between(&last, &current).iter().map(|rect| rect.loc.x).collect();
        assert_eq!(rects, vec![0, 30, 20, 60, 40]);
    }
}
