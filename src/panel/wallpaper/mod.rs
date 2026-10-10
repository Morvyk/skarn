//! The wallpaper (03 §6.13, contract A23, L4): what the wallpaper band shows on each output, the
//! cross-fade from one picture to the next, and the picker ([`picker`]).
//!
//! # The band
//!
//! The host opens a wallpaper surface on every output while `[panel.wallpaper] enable`, and draws
//! `panel_desktop` behind whatever the surface's frame holds (KIT.7). The picture is the helper's
//! `sharp` decode for the output's physical size, which the core requests and holds
//! ([`Skarn::panel_wallpaper`], CORE.3): the band draws it covering the output. A `contain` decode
//! comes at the output's full size with transparent margins (HLP.11), so the desktop shows around
//! it. A Background-layer client is drawn over the band (C27).
//!
//! # The cross-fade
//!
//! A new picture is uploaded ahead of drawing (the core prefetches it) in bands of a few MiB per
//! frame; a 4K picture takes some eight frames. The band keeps the one it shows until the new one
//! is complete, then fades from the old one (at `1 − t`) to the new one (at `t`) over
//! `[panel.wallpaper] transition_ms`. Whether a picture is complete is the image store's to say,
//! which a layout cannot reach, so [`Skarn::panel_wallpaper_poll`] looks once per main-loop turn
//! (after the frames of that turn uploaded their bands) and moves each output's [`BandState`] on;
//! only the fade itself animates, at the display's frames. A picture that is never complete (no GPU,
//! or an upload that failed) is shown without a fade once [`UPLOAD_PATIENCE`] passed, so the band
//! never keeps an outdated picture. After a change of output size the old picture is drawn scaled
//! until the new size's decode is there, and a picture the core let go of is dropped.

pub mod picker;

use std::{collections::BTreeMap, time::Duration};

use smithay::utils::{Logical, Size};

use super::{component::UiSurface, core::images, host::ShellId};
use crate::{
    state::Skarn,
    ui::kit::{
        image::{Fit, ImageKey},
        widget_id, Frame, ImageStyle, WidgetId,
    },
};

/// How long the band waits for a new picture's upload before it shows it without a fade: the
/// core keeps the replaced one for `transition_ms` and a second more ([`images::FADE_GRACE`]).
pub const UPLOAD_PATIENCE: Duration = images::FADE_GRACE;

/// How soon a fading band is laid out again: at the display's next frame.
const FADE_STEP: Duration = Duration::from_millis(1);

/// The band's pictures.
const PICTURE: WidgetId = widget_id("wallpaper/picture");

/// The opacities of the picture faded from and the one faded to, `elapsed` into a cross-fade of
/// `duration`: `1 − t` and `t`, in whole steps of 1/255 that always add up to one, so the two never
/// let the desktop show through more than a rounding's worth. A fade of no length is over at once.
pub fn crossfade_alpha(elapsed: Duration, duration: Duration) -> (u8, u8) {
    if duration.is_zero() || elapsed >= duration {
        return (0, 255);
    }
    let t = elapsed.as_secs_f64() / duration.as_secs_f64();
    let new = (t * 255.0).round().clamp(0.0, 255.0) as u8;
    (255 - new, new)
}

/// One output's band: the picture it shows, the one it fades from, and the one it waits for.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BandState {
    /// The picture shown, or faded to.
    pub shown: Option<ImageKey>,
    /// The picture faded from, while a fade runs.
    pub previous: Option<ImageKey>,
    /// When the running fade started (monotonic).
    pub fade_from: Option<Duration>,
    /// The next picture, not uploaded yet, and since when it is waited for.
    pub waiting: Option<(ImageKey, Duration)>,
}

impl BandState {
    /// Moves the band on at `now` towards `target` (the core's picture for the output; `None`
    /// while it has none, when the band keeps what it shows), a fade lasting `transition`.
    /// `stored(key)` is the image store's word on a picture: `None` when it does not have it,
    /// else whether its texture is complete. Returns whether what the band draws changed.
    pub fn step(
        &mut self,
        target: Option<ImageKey>,
        now: Duration,
        transition: Duration,
        stored: impl Fn(ImageKey) -> Option<bool>,
    ) -> bool {
        let before = self.clone();
        if self.fade_from.is_some_and(|from| now >= from + transition) {
            self.fade_from = None;
            self.previous = None;
        }
        // Pictures the core let go of are not drawn any more.
        if self.previous.is_some_and(|key| stored(key).is_none()) {
            self.previous = None;
            self.fade_from = None;
        }
        if self.shown.is_some_and(|key| stored(key).is_none()) {
            self.shown = None;
        }
        match target {
            None => self.waiting = None,
            Some(key) if Some(key) == self.shown => self.waiting = None,
            Some(key) => {
                let since = match self.waiting {
                    Some((waited, since)) if waited == key => since,
                    _ => now,
                };
                self.waiting = Some((key, since));
                let uploaded = stored(key) == Some(true);
                let patience = now >= since + UPLOAD_PATIENCE;
                if uploaded || patience {
                    self.waiting = None;
                    // Only a complete picture fades in; one that never uploaded just shows.
                    let fade = uploaded && !transition.is_zero();
                    self.previous = self.shown.filter(|_| fade);
                    self.fade_from = fade.then_some(now);
                    self.shown = Some(key);
                }
            }
        }
        *self != before
    }

    /// Whether a fade runs at `now`.
    pub fn fading(&self, now: Duration, transition: Duration) -> bool {
        self.fade_from.is_some_and(|from| now < from + transition)
    }

    /// The band's frame at `size` at `now`: the picture faded from and the one shown, covering
    /// the output (the host puts `panel_desktop` behind them).
    pub fn layout(&self, size: Size<i32, Logical>, now: Duration, transition: Duration) -> Frame {
        let mut frame = Frame::new(size);
        let bounds = frame.bounds();
        let (from, to) = match self.fade_from {
            Some(start) => crossfade_alpha(now.saturating_sub(start), transition),
            None => (0, 255),
        };
        let pictures = [(0, self.previous.filter(|_| from > 0), from), (1, self.shown, to)];
        for (part, key, opacity) in pictures {
            if let Some(key) = key {
                let style = ImageStyle {
                    fit: Fit::Cover,
                    opacity,
                    ..ImageStyle::default()
                };
                frame.image((PICTURE, part), bounds, key, style);
            }
        }
        frame
    }
}

/// Every output's band (see the module documentation), by output name.
#[derive(Debug, Default)]
pub struct Wallpapers {
    bands: BTreeMap<String, BandState>,
    /// `[panel.wallpaper] transition_ms`, as last looked at.
    transition: Duration,
}

impl Wallpapers {
    /// Output `output`'s band as it stands.
    pub fn band(&self, output: &str) -> Option<&BandState> {
        self.bands.get(output)
    }

    /// Moves output `output`'s band on ([`BandState::step`]), its fades lasting `transition`
    /// from now on; whether what it draws changed.
    pub fn step(
        &mut self,
        output: &str,
        target: Option<ImageKey>,
        now: Duration,
        transition: Duration,
        stored: impl Fn(ImageKey) -> Option<bool>,
    ) -> bool {
        self.transition = transition;
        let band = self.bands.entry(output.to_owned()).or_default();
        band.step(target, now, transition, stored)
    }

    /// Forgets the bands of the outputs `keep` does not name (their surfaces closed).
    fn retain(&mut self, keep: impl Fn(&str) -> bool) {
        self.bands.retain(|output, _| keep(output));
    }

    /// The band's frame of `output` at `size` at `now`.
    pub fn layout(&self, output: &str, size: Size<i32, Logical>, now: Duration) -> Frame {
        match self.bands.get(output) {
            Some(band) => band.layout(size, now, self.transition),
            None => Frame::new(size),
        }
    }

    /// When the band of `output` is to be laid out again: at the next frame while it fades.
    pub fn next_change(&self, output: &str, now: Duration) -> Option<Duration> {
        let band = self.bands.get(output)?;
        band.fading(now, self.transition).then_some(now + FADE_STEP)
    }
}

impl Skarn {
    /// Moves every output's wallpaper band on (see the module documentation): called once per
    /// main-loop turn while the panel is on, from `panel_refresh`. Cheap when nothing changes: a
    /// lookup per output.
    pub(crate) fn panel_wallpaper_poll(&mut self) {
        if self.panel.stand_in.is_some() {
            return;
        }
        let now: Duration = self.clock.now().into();
        let transition = Duration::from_millis(u64::from(self.panel.config.wallpaper.transition_ms));
        let surfaces: Vec<(ShellId, String)> = self
            .panel
            .ui
            .surfaces
            .iter()
            .filter_map(|(id, surface)| match surface {
                UiSurface::Wallpaper(output) => Some((*id, output.clone())),
                _ => None,
            })
            .collect();
        self.panel
            .ui
            .wallpapers
            .retain(|output| surfaces.iter().any(|(_, name)| name == output));
        for (id, name) in surfaces {
            let target = self
                .space
                .outputs()
                .find(|output| output.name() == name)
                .and_then(|output| self.panel_wallpaper(output).sharp)
                .map(images::key);
            let store = self.decorations.images();
            let changed = self.panel.ui.wallpapers.step(&name, target, now, transition, |key| {
                store.get(key).map(|info| info.uploaded)
            });
            if changed {
                let panel = &mut self.panel;
                panel.ui.bump(&mut panel.host, id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::kit::Prim;

    const A: ImageKey = ImageKey(1);
    const B: ImageKey = ImageKey(2);
    const FADE: Duration = Duration::from_millis(400);

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// The opacities of `frame`'s pictures, back to front.
    fn pictures(frame: &Frame) -> Vec<(ImageKey, u8)> {
        frame
            .prims
            .iter()
            .filter_map(|prim| match prim {
                Prim::Image { image, opacity, .. } => Some((*image, *opacity)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn crossfade_alpha_curve() {
        assert_eq!(crossfade_alpha(ms(0), FADE), (255, 0));
        assert_eq!(crossfade_alpha(ms(100), FADE), (191, 64));
        let (from, to) = crossfade_alpha(ms(200), FADE);
        assert_eq!(u16::from(from) + u16::from(to), 255);
        assert!(to == 127 || to == 128, "{to}");
        assert_eq!(crossfade_alpha(ms(400), FADE), (0, 255));
        assert_eq!(crossfade_alpha(ms(900), FADE), (0, 255));
        // Always rising, always adding up.
        let mut last = 0;
        for step in 0..=40 {
            let (from, to) = crossfade_alpha(ms(step * 10), FADE);
            assert!(to >= last);
            assert_eq!(u16::from(from) + u16::from(to), 255);
            last = to;
        }
        // No fade at all.
        assert_eq!(crossfade_alpha(ms(0), Duration::ZERO), (0, 255));
    }

    #[test]
    fn a_new_picture_waits_for_its_upload_then_fades_in() {
        let mut band = BandState::default();
        // The first picture arrives, not uploaded yet: nothing changes but the wait.
        let partial = |key| Some(key != A);
        band.step(Some(A), ms(0), FADE, partial);
        assert_eq!(band.shown, None);
        assert_eq!(band.waiting, Some((A, ms(0))));
        assert!(pictures(&band.layout((1280, 720).into(), ms(0), FADE)).is_empty());
        // Uploaded: it fades in from the desktop.
        assert!(band.step(Some(A), ms(50), FADE, |_| Some(true)));
        assert_eq!(
            (band.shown, band.previous, band.fade_from),
            (Some(A), None, Some(ms(50)))
        );
        assert_eq!(pictures(&band.layout((1280, 720).into(), ms(250), FADE)), [(A, 128)]);
        assert_eq!(band.next_change_for_test(ms(250)), Some(ms(251)));
        // Over.
        assert!(band.step(Some(A), ms(450), FADE, |_| Some(true)));
        assert_eq!(band.fade_from, None);
        assert_eq!(pictures(&band.layout((1280, 720).into(), ms(450), FADE)), [(A, 255)]);
        assert!(!band.step(Some(A), ms(460), FADE, |_| Some(true)), "nothing moves");

        // The next one: the old one stays whole until the new one is complete, then they
        // cross-fade.
        let b_partial = |key| Some(key != B);
        assert!(band.step(Some(B), ms(1000), FADE, b_partial));
        assert_eq!(pictures(&band.layout((1280, 720).into(), ms(1000), FADE)), [(A, 255)]);
        band.step(Some(B), ms(1100), FADE, |_| Some(true));
        let mid = pictures(&band.layout((1280, 720).into(), ms(1300), FADE));
        assert_eq!(mid, [(A, 127), (B, 128)]);
        band.step(Some(B), ms(1500), FADE, |_| Some(true));
        assert_eq!(pictures(&band.layout((1280, 720).into(), ms(1500), FADE)), [(B, 255)]);
    }

    #[test]
    fn a_picture_that_never_uploads_shows_after_the_patience() {
        let mut band = BandState {
            shown: Some(A),
            ..BandState::default()
        };
        let never = |key| Some(key == A);
        band.step(Some(B), ms(0), FADE, never);
        band.step(Some(B), ms(900), FADE, never);
        assert_eq!(band.shown, Some(A));
        band.step(Some(B), ms(0) + UPLOAD_PATIENCE, FADE, never);
        assert_eq!((band.shown, band.previous, band.fade_from), (Some(B), None, None));
    }

    #[test]
    fn the_band_keeps_its_picture_without_a_target_until_the_core_lets_go() {
        let mut band = BandState {
            shown: Some(A),
            ..BandState::default()
        };
        // An output of a new size: no picture for it yet, the old one is drawn scaled.
        assert!(!band.step(None, ms(0), FADE, |_| Some(true)));
        assert_eq!(band.shown, Some(A));
        // Released by the core: gone.
        assert!(band.step(None, ms(10), FADE, |_| None));
        assert_eq!(band.shown, None);
    }

    #[test]
    fn no_transition_switches_at_once() {
        let mut band = BandState {
            shown: Some(A),
            ..BandState::default()
        };
        band.step(Some(B), ms(0), Duration::ZERO, |_| Some(true));
        assert_eq!((band.shown, band.previous, band.fade_from), (Some(B), None, None));
    }

    /// The turn that brings the decoded picture moves the band on and has it repainted: on an
    /// idle desktop (Skarn just started, nothing moving) there is no later turn to do it, and the
    /// wallpaper waited for the pointer to move.
    #[test]
    fn the_turn_that_brings_the_picture_moves_the_band_on() {
        use skarn_panel_proto::panel::{Answer, Domain, ImageId, ImageUse, Object, Prefs, Req};

        use crate::{
            input::seat_tests::Watchdog,
            panel::testkit::{PanelHarness, OUT},
        };
        let Some(mut h) = PanelHarness::new() else {
            return;
        };
        let _watchdog = Watchdog::new("the wallpaper's first turn");
        h.helper.snapshot(
            Domain::Prefs,
            [Object::Prefs(Prefs {
                wallpaper: Some("/w/a.png".into()),
                ..Prefs::default()
            })],
        );
        h.helper.done();
        let req = loop {
            if let (req, Req::WallpaperDecode { blurred: false, .. }) = h.helper_request() {
                break req;
            }
        };
        let id = ImageId([9; 16]);
        h.helper.image(id, ImageUse::Wallpaper, 4, 4, &[0x80; 64]);
        h.helper.reply(req, Ok(Answer::Image(id)));
        h.turn();
        let band = h.state.panel.ui.wallpapers.band(OUT).cloned().unwrap_or_default();
        let key = images::key(id);
        assert!(
            band.waiting.map(|(waited, _)| waited) == Some(key) || band.shown == Some(key),
            "the band heard of the picture in the turn it came: {band:?}"
        );
        assert!(!h.state.panel.host.repaints_pending(), "and its repaint was asked for");
    }

    #[test]
    fn the_band_draws_the_helpers_picture_over_the_desktop() {
        use skarn_panel_proto::panel::{Answer, Domain, ImageId, ImageUse, Object, Prefs, Req};

        use crate::{
            input::seat_tests::Watchdog,
            panel::testkit::{PanelHarness, OUT},
        };
        let Some(mut h) = PanelHarness::new() else {
            return;
        };
        let _watchdog = Watchdog::new("the wallpaper band");
        h.helper.snapshot(
            Domain::Prefs,
            [Object::Prefs(Prefs {
                wallpaper: Some("/w/a.png".into()),
                ..Prefs::default()
            })],
        );
        h.helper.done();
        let req = loop {
            if let (req, Req::WallpaperDecode { blurred: false, .. }) = h.helper_request() {
                break req;
            }
        };
        let id = ImageId([7; 16]);
        h.helper.image(id, ImageUse::Wallpaper, 4, 4, &[0x80; 64]);
        h.helper.reply(req, Ok(Answer::Image(id)));
        // The harness draws no frames, so nothing uploads: once the patience is over, the band
        // shows the picture without a fade.
        h.turn_until("the band's picture", |state| {
            state.panel.ui.wallpapers.band(OUT).and_then(|band| band.shown) == Some(images::key(id))
        });
        h.state.panel_ensure_layouts();
        let surface = h.state.panel.host.wallpaper(OUT).expect("the output has a wallpaper");
        let frame = h.state.panel.host.frame(surface).expect("laid out");
        let desktop = h.state.panel.theme.desktop;
        let prims: Vec<_> = frame
            .prims
            .iter()
            .map(|prim| match prim {
                Prim::Fill { color, rect, .. } => (Some(*color), None, *rect),
                Prim::Image {
                    image, opacity, rect, ..
                } => (None, Some((*image, *opacity)), *rect),
                other => panic!("{other:?}"),
            })
            .collect();
        let whole = crate::ui::kit::rect(0, 0, 1280, 720);
        assert_eq!(
            prims,
            [
                (Some(desktop), None, whole),
                (None, Some((images::key(id), 255)), whole)
            ]
        );
    }

    impl BandState {
        fn next_change_for_test(&self, now: Duration) -> Option<Duration> {
            self.fading(now, FADE).then_some(now + FADE_STEP)
        }
    }
}
