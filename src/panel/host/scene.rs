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
//! # Shadows
//!
//! A surface whose [`SurfaceSpec::shadow`](super::SurfaceSpec::shadow) is set casts it, as
//! `[shadows]` has the panel's shadows look (`panel = "off"`: none; [`crate::shadows`]): its
//! painter paints a [`Prim::Shadow`] of the whole card behind the frame's own primitives
//! ([`Painter::paint_under`]), so the shadow is the last of the surface's elements, fades and
//! slides with it, and is in every list the surface is in (captures included). The frame the
//! source laid out is left alone: the shadow is the host's, not the component's (02 §6.2, A31).
//!
//! # Blur
//!
//! A surface the rules blur ([`SurfaceEffects::blurred`](super::SurfaceEffects::blurred)) asks the
//! display's [`BlurScene`] for a backdrop of its card (effects contract §6.3): the element goes
//! behind the frame's primitives and behind the card's shadow, so it is in the surface's own
//! group (the bar's padding group, the popup band) and what it blurs is what is behind the card,
//! not the card's own shadow, which is drawn over the blur like any shadow. The
//! surface's own elements damage as before; the backdrop only damages what changed beneath it, so
//! a hover, the clock or a caret in a blurred bar re-blur nothing. Its alpha is the open
//! transition's, so a fading popup fades its blur with it. A capture's list, the fullscreen branch
//! and the secure band (the lock screen: nothing is drawn behind it) pass no scene.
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
//! [`Painter::paint_under`]: crate::ui::kit::paint::Painter::paint_under

use std::time::Duration;

use smithay::{
    backend::renderer::element::{Element, Id},
    output::Output,
    utils::{Logical, Physical, Point, Rectangle, Scale},
};

use super::{Band, Drawn, OutputView, ShadowStyle, ShellHost, ShellId, ShellSource, SurfaceEffects, Veil};
use crate::{
    backend::render_elements::SkarnRenderElement,
    color::OutputColorState,
    decor::{physical_rect, Decorations},
    effects::{backdrop::BackdropRequest, blurred::BlurScene},
    panel::{stats::PanelStats, theme::PanelTheme, Panel},
    render::{CornerClip, VulkanRenderer},
    ui::kit::{
        paint::{PaintCx, ThumbImage, ThumbSource},
        widget_id, Frame, Prim, PrimKey, ThumbKey,
    },
};

/// The key of a surface's own shadow in its painter (no widget of a source has it).
const SHADOW: PrimKey = (widget_id("host/shadow"), 0);

/// The shadow `style` of the card `frame` lays out, behind everything in it, and not under the card
/// itself (corner `card_radius`): a translucent bar or popup does not show its own shadow through
/// itself, so it looks the same with a shadow (floating) and without one (flat).
fn surface_shadow(frame: &Frame, style: ShadowStyle, card_radius: f32) -> Prim {
    Prim::Shadow {
        key: SHADOW,
        rect: frame.bounds(),
        radii: style.radii,
        blur: style.blur,
        spread: style.spread,
        offset: style.offset,
        color: style.color,
        clip: None,
        hole: Some(card_radius),
    }
}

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
    /// Where the live thumbnails of `Prim::Thumb`s are (the hover previews, CMP.6): the display's
    /// list only ([`ShellScene::with_thumbnails`]).
    thumbnails: Option<&'a crate::capture::CaptureState>,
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
        let source = super::super::source(&self.stand_in, &self.ui);
        Some(ShellScene {
            host: &mut self.host,
            source,
            theme: &self.theme,
            stats: &mut self.stats,
            now,
            capture,
            thumbnails: None,
        })
    }

    /// A display frame of `output` was drawn (`rendered`: something changed and it was queued):
    /// its panel damage becomes `last_damage` and it counts in `frames` (A30).
    pub fn frame_done(&mut self, output: &str, rendered: bool) {
        self.host.finish_frame(output, rendered, &mut self.stats);
    }
}

impl<'a> ShellScene<'a> {
    /// The list with the live thumbnails of `capture` (the display's list; a capture's never
    /// shows them).
    pub fn with_thumbnails(mut self, capture: &'a crate::capture::CaptureState) -> ShellScene<'a> {
        if !self.capture {
            self.thumbnails = Some(capture);
        }
        self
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
    /// budget, and another frame is wanted while any is unfinished, and once more after the last
    /// one finished: the turn of that frame is where the panel sees it complete (a wallpaper
    /// waiting for its upload shows then), which nothing else would bring on an idle desktop.
    pub fn end(&mut self, output: &Output, renderer: &mut VulkanRenderer, deco: &mut Decorations) {
        if self.capture {
            return;
        }
        let uploading = deco.images().uploads_wanted();
        if deco.images_mut().upload_wanted(renderer) || uploading {
            self.wish(&output.name(), self.now);
        }
    }

    /// Whether a popup is open on `output` (the fullscreen branch draws the popup band then).
    pub fn has_popup(&self, output: &Output) -> bool {
        self.host.is_open(Band::Popup, Some(&output.name()))
    }

    /// `band`'s elements on `output`, front to back, drawn at `scale` for `output_color`;
    /// nothing when the band does not show there. `blur` is the display's blur for the list
    /// (`None` in a capture, over a fullscreen window and for the secure band): the surfaces the
    /// rules blur get their backdrop from it.
    #[allow(clippy::too_many_arguments)]
    pub fn band(
        &mut self,
        band: Band,
        output: &Output,
        renderer: &mut VulkanRenderer,
        deco: &mut Decorations,
        scale: Scale<f64>,
        output_color: &OutputColorState,
        mut blur: Option<&mut BlurScene<'_>>,
    ) -> Vec<SkarnRenderElement> {
        let name = output.name();
        if !self.host.visible(&name).band(band) {
            return Vec::new();
        }
        // A hidden bar (autohide, dodge) is not in the scene: nothing to draw, nothing to damage.
        if band == Band::Bar && !self.host.bar_drawn(&name, self.now) {
            return Vec::new();
        }
        let stack = self.host.stack(band, &name);
        let mut elements = Vec::new();
        for id in stack.iter().rev() {
            // The lock screen has nothing behind it (§6.4): its band never reaches a builder.
            let blur = blur.as_deref_mut().filter(|_| band != Band::Secure);
            elements.extend(self.paint(*id, &name, renderer, deco, scale, output_color, blur));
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

    /// `id`'s elements, laid out first if needed, with its backdrop when `blur` is given and the
    /// rules blur it.
    #[allow(clippy::too_many_arguments)]
    fn paint(
        &mut self,
        id: ShellId,
        output: &str,
        renderer: &mut VulkanRenderer,
        deco: &mut Decorations,
        scale: Scale<f64>,
        output_color: &OutputColorState,
        blur: Option<&mut BlurScene<'_>>,
    ) -> Vec<SkarnRenderElement> {
        let (now, capture, source) = (self.now, self.capture, self.source);
        let pictures = self.thumbnails;
        if !self.host.ensure_layout(id, source, deco, self.theme, now, self.stats) {
            return Vec::new();
        }
        // What the rules say of the surface, stored by the host: the engine never runs here (§2.6).
        let rule = self.host.opacity(id);
        let bar_motion = self.host.bar_motion(output, self.theme, now);
        let Some(surface) = self.host.surfaces.get_mut(&id) else {
            return Vec::new();
        };
        let (Some(laid), Some(rect)) = (surface.laid.as_ref(), surface.rect) else {
            return Vec::new();
        };
        let since = now.saturating_sub(surface.opened);
        let step = surface.spec.animation.map(|transition| transition.at(since));
        let mut animating = surface.spec.animation.is_some_and(|transition| !transition.done(since));
        // The bar slides and fades with how shown it is, and keeps asking for frames while it
        // moves (and only then).
        let (slide, shown) = if surface.spec.band == Band::Bar {
            animating |= bar_motion.2;
            (bar_motion.0, bar_motion.1)
        } else {
            ((0.0, 0.0), 1.0)
        };
        let thumbs = Thumbs {
            source,
            capture: pictures.filter(|_| !capture),
        };
        let painter = surface.painters.painter(scale.x, now);
        let mut cx = PaintCx {
            origin: rect.loc,
            offset: step.map_or(Point::default(), |step| {
                Point::from((f64::from(step.offset.0), f64::from(step.offset.1)))
            }) + Point::from((f64::from(slide.0), f64::from(slide.1))),
            // The open transition's factor times the rule's: the whole card, its shadow and its
            // text fade together (§3.3).
            opacity: step.map_or(1.0, |step| step.opacity) * rule * shown,
            scale,
            renderer,
            deco,
            thumbs: &thumbs,
            output_color,
        };
        let card_radius = surface.spec.corner_radii[0];
        // The preset the surface asks for, as `[shadows]` has the panel's shadows look (or none).
        let shadow = surface
            .spec
            .shadow
            .and_then(|preset| self.theme.shadows.of_panel(preset))
            .map(|style| surface_shadow(&laid.frame, style, card_radius));
        let mut elements = painter.paint_under(shadow.as_ref(), &laid.frame, &mut cx);
        if let (Some(blur), Some(fx)) = (blur, surface.fx.as_ref().filter(|fx| fx.blurred())) {
            let slid = Point::from((slide.0.round() as i32, slide.1.round() as i32));
            let card = physical_rect(rect.loc + slid, laid.frame.bounds(), scale);
            let alpha = step.map_or(1.0, |step| step.opacity) * shown;
            let backdrop = backdrop_request(&surface.backdrop, fx, card, surface.spec.corner_radii, alpha, blur);
            if let Some(backdrop) = backdrop {
                // The last of the surface's elements: behind the frame and behind the shadow, so
                // the shadow is drawn over the blur like a real one and is not in the backdrop's
                // own beneath list (it would be blurred into it and re-blur it while it fades).
                elements.push(backdrop);
            }
        }
        let pending = painter.pending();
        let painted = (laid.serial, (scale.x * 1000.0).round() as u32);
        if surface.painted != Some(painted) {
            // A new frame, or a scale this surface was not painted at: its textures are made.
            surface.painted = Some(painted);
            self.stats.rasters += 1;
        }
        if capture {
            // What the capture must not show of it (a shielded window's notification, its hover
            // preview): opaque black over the surface's own elements, where the card is now.
            let veiled: Vec<crate::ui::kit::Rect> = match source.veil(id) {
                Veil::None => Vec::new(),
                Veil::All => vec![laid.frame.bounds()],
                Veil::Widgets(widgets) => widgets
                    .into_iter()
                    .filter_map(|widget| super::anchors::widget_in(&laid.frame, widget))
                    .collect(),
            };
            if !veiled.is_empty() {
                let moved = step.map_or((0.0, 0.0), |step| (f64::from(step.offset.0), f64::from(step.offset.1)));
                let at = rect.loc
                    + Point::from(((moved.0 + f64::from(slide.0)).round() as i32, (moved.1 + f64::from(slide.1)).round() as i32));
                while surface.veils.len() < veiled.len() {
                    surface.veils.push(smithay::backend::renderer::element::Id::new());
                }
                let mut black: Vec<SkarnRenderElement> = veiled
                    .iter()
                    .zip(&surface.veils)
                    .map(|(part, id)| {
                        crate::capture::shield::black(id.clone(), physical_rect(at, *part, scale), output_color)
                    })
                    .collect();
                black.append(&mut elements);
                elements = black;
            }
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

/// The backdrop of the card `card` (physical, in the list's space) of the surface `owner`: the
/// rules' parameters over `[blur]`, the card's corner `radii` (logical pixels, times the list's
/// scale) when all of it is on the output, `alpha` the open transition's. `None` when `[blur]` is
/// off, the card is off the output or a limit of the context refuses it.
fn backdrop_request(
    owner: &Id,
    fx: &SurfaceEffects,
    card: Rectangle<i32, Physical>,
    radii: [f32; 4],
    alpha: f32,
    blur: &mut BlurScene<'_>,
) -> Option<SkarnRenderElement> {
    if !blur.config().enabled {
        return None;
    }
    let (scale, output) = blur.list();
    let shape = card.intersection(output).filter(|rect| !rect.is_empty())?;
    let corner = (shape == card).then(|| CornerClip {
        rect: card,
        radii: radii.map(|radius| radius * scale.x as f32),
    });
    let params = fx.resolved.look.over(blur.config());
    blur.request(
        BackdropRequest {
            owner: owner.clone(),
            shape: vec![shape],
            params,
            alpha,
        },
        corner,
    )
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

/// The pictures of a surface's thumbnails: its source's, from the capture state's live
/// thumbnails; none in a capture (a picture of an output inside that output's capture would show
/// itself a frame late, 02 §11.3).
struct Thumbs<'a> {
    source: &'a dyn ShellSource,
    capture: Option<&'a crate::capture::CaptureState>,
}

impl ThumbSource for Thumbs<'_> {
    fn thumbnail(&self, key: ThumbKey) -> Option<ThumbImage<'_>> {
        self.source.thumbnail(key, self.capture?)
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

    /// 02 §18 KIT.7's shadow check (KIT.5): on a headless compositor that renders, the popup
    /// band of a popup with a shadow ends with one shadow element, behind the card, around the
    /// card's box moved by the shadow's offset; a tooltip without one casts none.
    #[test]
    fn a_popup_with_a_shadow_casts_it_behind_its_card_and_a_tooltip_casts_none() {
        use std::rc::Rc;

        use crate::{
            backend::{
                device::OutputId,
                headless::{headless_for_tests, HeadlessOutputSpec},
            },
            config::Config,
            input::seat_tests::Harness,
            panel::{
                host::{
                    tests::{Shared, TestSource, TestSurface},
                    Place, SurfaceSpec,
                },
                StandIn,
            },
            render::ShadowParams,
        };

        let Some(mut harness) = Harness::new() else {
            return;
        };
        if let Err(why) = headless_for_tests(&mut harness.state) {
            eprintln!("skipped: {why}");
            return;
        }
        let spec = HeadlessOutputSpec::parse("HEADLESS-1=640x480@60").unwrap();
        let output = harness
            .state
            .add_headless_output(&spec)
            .expect("the output is added")
            .expect("the output is enabled");
        let source = Rc::new(TestSource::default());
        harness.state.panel.stand_in = Some(StandIn(Box::new(Shared(source.clone()))));
        let mut on = Config::without_panel();
        on.general.panel = true;
        harness.state.apply_panel_config(&Config::without_panel(), &on);
        harness.dispatch();

        // The popup band's elements, front to back, and the shadows among them.
        let band = |harness: &mut Harness| -> (Vec<SkarnRenderElement>, Vec<ShadowParams>) {
            let now: Duration = harness.state.clock.now().into();
            let scale = Scale::from(1.0);
            let sdr = OutputColorState::SDR;
            let id = output.user_data().get::<OutputId>().copied().unwrap();
            let state = &mut harness.state;
            let device = state.backend.devices.get_mut(&id.node).unwrap();
            let mut shell = state.panel.scene(now, false).expect("the panel has surfaces");
            shell.begin(&output, &mut device.renderer, &mut state.decorations);
            let elements = shell.band(
                Band::Popup,
                &output,
                &mut device.renderer,
                &mut state.decorations,
                scale,
                &sdr,
                None,
            );
            let shadows = elements
                .iter()
                .filter_map(|element| match element {
                    SkarnRenderElement::Shadow(shadow) => Some(shadow.inner().shadow()),
                    _ => None,
                })
                .collect();
            (elements, shadows)
        };

        let now: Duration = harness.state.clock.now().into();
        let popup = harness.state.panel.host.open(
            SurfaceSpec {
                shadow: Some(ShadowStyle::POPUP),
                ..SurfaceSpec::new(Band::Popup, "HEADLESS-1", Place::Centred)
            },
            now,
        );
        source.set(popup, TestSurface::Popup);
        let (elements, shadows) = band(&mut harness);
        let card = harness.state.panel.host.rect(popup).expect("the popup is placed");
        assert_eq!(shadows.len(), 1, "{elements:?}");
        // Behind the card: the last of the band's elements, the card's fill right in front of it.
        assert!(
            matches!(elements.last(), Some(SkarnRenderElement::Shadow(_))),
            "{elements:?}"
        );
        let scale = Scale::from(1.0);
        let fill = &elements[elements.len() - 2];
        assert!(matches!(fill, SkarnRenderElement::Solid(_)), "{fill:?}");
        assert_eq!(fill.geometry(scale), card.to_physical_precise_round(1.0));
        let shadow = shadows[0];
        let (dx, dy) = ShadowStyle::POPUP.offset;
        let expected = Rectangle::new(card.loc + Point::from((dx, dy)), card.size).to_physical_precise_round(1.0);
        assert_eq!(shadow.rect, expected);
        assert_eq!(shadow.radii, ShadowStyle::POPUP.radii);
        assert_eq!(shadow.sigma, ShadowStyle::POPUP.blur);
        assert!((shadow.color.a() - 0.4).abs() < 0.01, "{:?}", shadow.color);
        let reach = ShadowParams::reach(shadow.sigma);
        let geometry = elements.last().unwrap().geometry(scale);
        assert_eq!(
            geometry,
            Rectangle::new(
                expected.loc - Point::from((reach, reach)),
                (expected.size.w + 2 * reach, expected.size.h + 2 * reach).into()
            )
        );
        // Painted again unchanged: the same shadow element at the same commit (no damage).
        let (again, _) = band(&mut harness);
        let (before, after) = (elements.last().unwrap(), again.last().unwrap());
        assert_eq!(
            (before.id(), before.current_commit()),
            (after.id(), after.current_commit())
        );

        // `[shadows] panel = "even"`: the same shadow with no offset, around the card's own box;
        // "off": the popup casts none, and the rest of it is drawn as before.
        use crate::shadows::{ShadowKind, ShadowLook};
        harness.state.panel.theme.shadows = ShadowLook {
            kind: ShadowKind::Even,
            ..ShadowLook::PANEL
        };
        let (_, shadows) = band(&mut harness);
        assert_eq!(shadows.len(), 1);
        assert_eq!(shadows[0].rect, card.to_physical_precise_round(1.0));
        assert_eq!(shadows[0].sigma, ShadowStyle::POPUP.blur);
        harness.state.panel.theme.shadows = ShadowLook {
            size: 24.0,
            opacity: 0.2,
            ..ShadowLook::PANEL
        };
        let (_, shadows) = band(&mut harness);
        assert_eq!(shadows[0].sigma, 24.0, "twice the size, twice the blur");
        assert!((shadows[0].color.a() - 0.2).abs() < 0.01, "{:?}", shadows[0].color);
        harness.state.panel.theme.shadows = ShadowLook::OFF;
        let (without, shadows) = band(&mut harness);
        assert!(shadows.is_empty(), "{without:?}");
        assert_eq!(without.len(), elements.len() - 1, "only the shadow is gone");
        harness.state.panel.theme.shadows = ShadowLook::PANEL;

        // A tooltip, without a shadow, casts none.
        harness.state.panel.host.close(popup);
        let now: Duration = harness.state.clock.now().into();
        let tooltip = harness.state.panel.host.open(
            SurfaceSpec {
                input: false,
                ..SurfaceSpec::new(Band::Popup, "HEADLESS-1", Place::Centred)
            },
            now,
        );
        source.set(tooltip, TestSurface::Tooltip);
        let (elements, shadows) = band(&mut harness);
        assert!(!elements.is_empty());
        assert!(shadows.is_empty(), "{elements:?}");
    }
}
