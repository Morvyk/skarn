//! The sharing indicator: a small pill in the top-right corner of every output while an
//! application captures the screen — a screencast through the portal, a recorder such as
//! wl-screenrec or OBS, a screenshot tool that takes its time.
//!
//! It shows once image capture sessions ([`CaptureState::active_sessions`]) have existed without
//! a break for [`DELAY`], and goes the moment the last one ends. The delay keeps a screenshot
//! (grim captures one frame and is gone within milliseconds) from flashing it over every output.
//! Cursor sessions and the dialogs' thumbnails do not count: they share nothing an image session
//! does not. `[capture] indicator = false` hides it, also while it shows; the `stop-sharing`
//! binding ends every session ([`CaptureState::stop_all`]), which hides it too.
//!
//! An application the user let control the seat ([`crate::portal::remote`]) is announced the
//! same way, by the same pill: it counts as a session, and the label says what is going on
//! ([`Announced`]): the screen is shared, the seat is controlled, or both.
//!
//! Like the dialogs it is an overlay ([`overlay_elements`]): in front of every client, never in
//! a capture or a thumbnail, so it does not show up in the stream it announces. It takes no
//! input, and clicks go to whatever is under it: a pill that stopped every stream when a click
//! meant for the window below landed on it would end a meeting's screen share by accident.
//!
//! # Time
//!
//! [`Indicator::update`] takes the number of sessions, the config and the time (the monotonic
//! clock, as a [`Duration`]) as arguments, so the tests run on a made-up clock. The compositor
//! calls it whenever the sessions change ([`Skarn::on_capture_sessions_changed`]), after a
//! config reload, and from a timer while it waits for the delay: on an idle screen nothing else
//! would repaint to show it. One timer is armed at a time; it fires at the earliest moment the
//! indicator can be due, and waits on if the sessions had a break meanwhile.
//!
//! # Drawing
//!
//! The pill has the dialogs' card colour and edge ([`Theme`], from `[decorations]`), a dot in
//! the danger colour (`close_hover`, red by default) where a recording light would be, and the
//! label ([`Announced::label`]) in the text colour. It is built with the widget kit and drawn by
//! its painter, one per output: the label is measured and rasterised at each output's scale, so
//! the pill fits it exactly and is sharp at fractional scales, and like everything the dialogs
//! draw it is sRGB SDR content that HDR outputs convert. An output too narrow for the label gets
//! it shortened; without fonts the pill is the dot alone.
//!
//! [`CaptureState::active_sessions`]: crate::capture::CaptureState::active_sessions
//! [`CaptureState::stop_all`]: crate::capture::CaptureState::stop_all
//! [`overlay_elements`]: crate::backend::overlay::overlay_elements
//! [`Skarn::on_capture_sessions_changed`]: crate::state::Skarn::on_capture_sessions_changed

use std::{collections::HashMap, time::Duration};

use smithay::{
    output::Output,
    reexports::calloop::timer::{TimeoutAction, Timer},
    utils::{Logical, Point, Scale, Size},
};
use tracing::{debug, warn};

use super::{
    kit::{
        inset,
        paint::{NoThumbnails, Painter},
        rect, widget_id, Align, Frame, TextStyle, Theme, WidgetId,
    },
    output_logical, strings,
};
use crate::{
    backend::render_elements::SkarnRenderElement,
    color::OutputColorState,
    decor::{text::FontSpec, Decorations},
    render::VulkanRenderer,
    state::Skarn,
};

/// How long image capture sessions exist without a break before the indicator shows.
pub const DELAY: Duration = Duration::from_millis(500);

/// Between the pill and the output's top and right edges, in logical pixels.
pub const MARGIN: i32 = 8;

/// Above and below the label, inside the pill.
const PADDING: i32 = 6;

/// The pill's widget. Its parts: the edge, the body, the dot and the label.
const PILL: WidgetId = widget_id("indicator");

/// What the indicator says is going on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Announced {
    /// The screen is captured.
    #[default]
    Sharing,
    /// An application controls the seat.
    Control,
    /// Both.
    SharingAndControl,
}

impl Announced {
    /// What `captures` image capture sessions and `remote` remote control sessions come to;
    /// `None` when there is nothing to announce.
    pub fn of(captures: usize, remote: usize) -> Option<Announced> {
        match (captures > 0, remote > 0) {
            (true, false) => Some(Announced::Sharing),
            (false, true) => Some(Announced::Control),
            (true, true) => Some(Announced::SharingAndControl),
            (false, false) => None,
        }
    }

    /// The pill's label.
    pub fn label(self) -> &'static str {
        match self {
            Announced::Sharing => strings::SHARING,
            Announced::Control => strings::REMOTE_CONTROL,
            Announced::SharingAndControl => strings::SHARING_AND_CONTROL,
        }
    }
}

/// What the compositor does after [`Indicator::update`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Update {
    /// The indicator appeared or went: every output is drawn again.
    pub repaint: bool,
    /// It waits for [`DELAY`] and no timer is armed: arm one to update it again after this long.
    pub arm: Option<Duration>,
}

/// What the pill was laid out for on an output: the decorations' generation (the theme and the
/// font), the output's logical size and its scale.
#[derive(Clone, Copy, Debug, PartialEq)]
struct PillKey {
    generation: u64,
    host: Size<i32, Logical>,
    scale: f64,
}

/// The pill as laid out and drawn on one output.
#[derive(Debug, Default)]
struct OutputPill {
    /// What `frame` was laid out for; `None` before the first paint.
    key: Option<PillKey>,
    frame: Frame,
    /// Where the pill goes, output-local.
    origin: Point<i32, Logical>,
    painter: Painter,
}

/// The sharing indicator (see the module documentation).
#[derive(Debug, Default)]
pub struct Indicator {
    /// Since when image capture sessions have existed without a break; `None` while none does.
    since: Option<Duration>,
    /// What the label says.
    announced: Announced,
    /// Whether it shows.
    visible: bool,
    /// A timer is armed to update it once it is due.
    timer: bool,
    /// The pill on each output it was drawn on since it appeared, by output name.
    outputs: HashMap<String, OutputPill>,
}

impl Indicator {
    /// Brings the indicator up to date at `now`: `sessions` image capture sessions exist, and
    /// `[capture] indicator` is `enabled`. It shows while it is enabled and sessions have existed
    /// for [`DELAY`] without a break, so it goes when the last session ends or it is disabled,
    /// and shows at once when it is enabled after the delay.
    pub fn update(&mut self, sessions: usize, enabled: bool, now: Duration) -> Update {
        if sessions == 0 {
            self.since = None;
        } else if self.since.is_none() {
            self.since = Some(now);
        }
        let due = self.since.map(|since| since + DELAY);
        let visible = enabled && due.is_some_and(|due| now >= due);
        let repaint = visible != self.visible;
        if repaint {
            debug!(visible, sessions, "sharing indicator");
        }
        self.visible = visible;
        if !visible {
            // The pills' textures go with it.
            self.outputs.clear();
        }
        // A timer armed already fires no later than this one would: `since` only moves on.
        let arm = due
            .filter(|_| enabled && !visible && !self.timer)
            .map(|due| due.saturating_sub(now));
        self.timer |= arm.is_some();
        Update { repaint, arm }
    }

    /// What the sessions there are come to: the label follows. Returns whether the pill shows
    /// and must be drawn again for it.
    pub fn announce(&mut self, announced: Announced) -> bool {
        if self.announced == announced {
            return false;
        }
        self.announced = announced;
        // Laid out for the old label.
        self.outputs.clear();
        self.visible
    }

    /// What the label says.
    #[cfg(test)]
    pub fn announced(&self) -> Announced {
        self.announced
    }

    /// The timer armed for the indicator fired, or could not be armed.
    pub fn timer_ended(&mut self) {
        self.timer = false;
    }

    /// Whether the indicator shows.
    pub fn visible(&self) -> bool {
        self.visible
    }

    /// The indicator's render elements on `output`, front to back, drawn at `scale` for the
    /// colour state `output_color`: none while it is hidden.
    pub(crate) fn output_elements(
        &mut self,
        output: &Output,
        renderer: &mut VulkanRenderer,
        deco: &mut Decorations,
        scale: Scale<f64>,
        output_color: &OutputColorState,
    ) -> Vec<SkarnRenderElement> {
        if !self.visible {
            return Vec::new();
        }
        let Some((host, _)) = output_logical(output) else {
            return Vec::new();
        };
        let key = PillKey {
            generation: deco.generation(),
            host,
            scale: scale.x,
        };
        let text = self.announced.label();
        let pill = self.outputs.entry(output.name()).or_default();
        if pill.key != Some(key) {
            // A config reload restyles it, a new mode or scale moves it.
            let theme = Theme::new(deco.config(), key.generation);
            (pill.frame, pill.origin) = layout(&theme, text, label_width(deco, &theme, text, scale.x), host);
            pill.key = Some(key);
        }
        pill.painter.elements(
            &pill.frame,
            pill.origin,
            scale,
            renderer,
            deco,
            &NoThumbnails,
            output_color,
        )
    }

    /// The pill as last drawn on `output`: its frame and where it went, output-local (for the
    /// preview's checks).
    pub(crate) fn drawn(&self, output: &Output) -> Option<(&Frame, Point<i32, Logical>)> {
        let pill = self.outputs.get(&output.name())?;
        Some((&pill.frame, pill.origin))
    }
}

/// The pill for the label `text`, `label` logical pixels wide (`None`: no text can be drawn, the
/// dot alone), in the top-right corner of an output of logical size `host`: its frame and where
/// it goes, output-local. A label wider than the output leaves room for is cut short (the
/// painter ellipsises it).
fn layout(theme: &Theme, text: &str, label: Option<i32>, host: Size<i32, Logical>) -> (Frame, Point<i32, Logical>) {
    let h = theme.line(TextStyle::Heading) + 2 * PADDING;
    // The dot sits in the pill's rounded left end, as far from its top, bottom and left edges:
    // a third of the height, or a pixel more for a whole number of pixels on either side.
    let mut dot = h / 3;
    if (h - dot) % 2 != 0 {
        dot += 1;
    }
    let around = (h - dot) / 2;
    // The label follows a little closer than that, and ends where the right end starts to round.
    let label_x = around + dot + around * 3 / 4;
    let end = h / 2;
    let room = host.w - 2 * MARGIN;
    let w = match label {
        Some(label) => (label_x + label + end).min(room).max(h),
        None => h,
    };
    let mut frame = Frame::new((w, h).into());
    let radius = h as f32 / 2.0;
    frame.fill((PILL, 0), frame.bounds(), theme.outline.with_alpha(255), [radius; 4]);
    frame.fill((PILL, 1), inset(frame.bounds(), 1), theme.card, [radius - 1.0; 4]);
    let dot_x = if label.is_some() { around } else { (w - dot) / 2 };
    frame.fill(
        (PILL, 2),
        rect(dot_x, around, dot, dot),
        theme.danger.with_alpha(255),
        [dot as f32 / 2.0; 4],
    );
    if label.is_some() {
        frame.text(
            (PILL, 3),
            rect(label_x, 0, w - label_x - end, h),
            text,
            theme.font(TextStyle::Heading),
            theme.text,
            Align::Start,
        );
    }
    (frame, (host.w - MARGIN - w, MARGIN).into())
}

/// The width of the label `text` in logical pixels on an output at scale `sf`: the text as the
/// painter rasterises it there, and a pixel to spare for the rounding of its rectangle's
/// corners. `None` when no text can be drawn (no fonts).
fn label_width(deco: &mut Decorations, theme: &Theme, text: &str, sf: f64) -> Option<i32> {
    // As the painter has the scale.
    let sf = sf.max(0.1);
    let font = theme.font(TextStyle::Heading);
    let spec = FontSpec {
        family: deco.font_spec(sf).family,
        size_px: font.size * sf as f32,
        bold: font.bold,
    };
    let image = deco
        .text_renderer()?
        .render(text, &spec, u32::MAX, theme.text)?;
    Some(((f64::from(image.width) + 1.0) / sf).ceil() as i32)
}

impl Skarn {
    /// The image capture sessions or the remote control sessions changed, or
    /// `[capture] indicator` may have (a config reload): the sharing indicator follows, with a
    /// timer while it waits for [`DELAY`].
    pub(crate) fn ui_sharing_changed(&mut self) {
        let Some(after) = self.ui_sharing_update() else {
            return;
        };
        let timer = Timer::from_duration(after);
        let inserted = self.handle.insert_source(timer, |_, _, state| {
            state.ui.indicator.timer_ended();
            match state.ui_sharing_update() {
                Some(after) => TimeoutAction::ToDuration(after),
                None => TimeoutAction::Drop,
            }
        });
        if let Err(err) = inserted {
            warn!("the sharing indicator will not show: {}", err.error);
            self.ui.indicator.timer_ended();
        }
    }

    /// Brings the sharing indicator up to date with the sessions and the config now; every output
    /// is drawn again when it appeared or went. Returns when to update it again, if a timer is to
    /// be armed for it.
    fn ui_sharing_update(&mut self) -> Option<Duration> {
        let captures = self.capture.active_sessions();
        // An application that controls the seat is announced like one that sees the screen.
        let remote = self.portal.remote.granted();
        let relabelled = Announced::of(captures, remote).is_some_and(|announced| self.ui.indicator.announce(announced));
        let enabled = self.config.capture.indicator;
        let update = self
            .ui
            .indicator
            .update(captures + remote, enabled, self.clock.now().into());
        if update.repaint || relabelled {
            self.schedule_repaint_all();
        }
        update.arm
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::{
        decor::DecorationsConfig,
        ui::kit::{Prim, Rect},
    };

    fn ms(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    /// The compositor's side of the indicator on a made-up clock: the sessions, the config, the
    /// timer the indicator asks for and the repaints, as `Skarn::ui_sharing_changed` has them.
    struct Sharing {
        indicator: Indicator,
        sessions: usize,
        enabled: bool,
        /// When the armed timer fires.
        timer: Option<Duration>,
        repaints: usize,
    }

    impl Sharing {
        fn new(enabled: bool) -> Sharing {
            Sharing {
                indicator: Indicator::default(),
                sessions: 0,
                enabled,
                timer: None,
                repaints: 0,
            }
        }

        /// What `Skarn::ui_sharing_update` does at `now`, and the timer armed when it is asked for.
        fn update(&mut self, now: Duration) {
            let update = self.indicator.update(self.sessions, self.enabled, now);
            self.repaints += usize::from(update.repaint);
            if let Some(after) = update.arm {
                assert!(self.timer.is_none(), "a second timer at {now:?}");
                self.timer = Some(now + after);
            }
        }

        /// Lets time pass up to `now`: the timer fires when it is due, and waits on if the
        /// indicator asks for it again.
        fn run(&mut self, now: Duration) {
            while let Some(at) = self.timer.filter(|at| *at <= now) {
                self.timer = None;
                self.indicator.timer_ended();
                self.update(at);
            }
        }

        /// `sessions` image sessions exist from `now` on (`on_capture_sessions_changed`).
        fn sessions(&mut self, sessions: usize, now: Duration) {
            self.run(now);
            self.sessions = sessions;
            self.update(now);
        }

        /// The config reloaded at `now` says `indicator = enabled`.
        fn reload(&mut self, enabled: bool, now: Duration) {
            self.run(now);
            self.enabled = enabled;
            self.update(now);
        }

        fn visible_at(&mut self, now: Duration) -> bool {
            self.run(now);
            self.indicator.visible()
        }
    }

    #[test]
    fn sharing_shows_after_half_a_second() {
        let mut sharing = Sharing::new(true);
        sharing.sessions(1, ms(1000));
        assert!(!sharing.indicator.visible());
        assert_eq!(sharing.timer, Some(ms(1500)), "a timer for the delay");
        // More sessions while it waits: the same timer.
        sharing.sessions(2, ms(1200));
        sharing.sessions(3, ms(1300));
        assert_eq!(sharing.timer, Some(ms(1500)));
        assert!(!sharing.visible_at(ms(1499)));
        assert_eq!(sharing.repaints, 0);
        assert!(sharing.visible_at(ms(1500)));
        assert_eq!(sharing.repaints, 1, "every output is drawn again");
        assert_eq!(sharing.timer, None);
        // Sessions coming and going while some remain change nothing.
        sharing.sessions(1, ms(2000));
        sharing.sessions(4, ms(2100));
        assert!(sharing.visible_at(ms(5000)));
        assert_eq!((sharing.repaints, sharing.timer), (1, None));
    }

    #[test]
    fn a_screenshot_never_shows_it() {
        let mut sharing = Sharing::new(true);
        // grim: one session, one frame, gone.
        sharing.sessions(1, ms(0));
        sharing.sessions(0, ms(40));
        assert!(!sharing.visible_at(ms(500)), "the timer fires for nothing");
        assert_eq!(sharing.timer, None, "and is not armed again");
        // A burst of screenshots, each shorter than the delay and with breaks between them.
        for shot in 0..20 {
            sharing.sessions(1, ms(1000 + shot * 100));
            sharing.sessions(0, ms(1000 + shot * 100 + 60));
        }
        assert!(!sharing.visible_at(ms(10_000)));
        assert_eq!(sharing.repaints, 0, "never drawn");
        assert_eq!(sharing.timer, None);
    }

    #[test]
    fn overlapping_sessions_count_from_the_first() {
        let mut sharing = Sharing::new(true);
        sharing.sessions(1, ms(0));
        sharing.sessions(2, ms(300));
        sharing.sessions(1, ms(400));
        // Sessions existed without a break since 0, though none of them for the whole delay.
        assert!(sharing.visible_at(ms(500)));
    }

    #[test]
    fn a_break_starts_the_wait_again() {
        let mut sharing = Sharing::new(true);
        sharing.sessions(1, ms(0));
        sharing.sessions(0, ms(300));
        sharing.sessions(1, ms(400));
        // The timer armed at 0 fires and waits on for the session of 400.
        assert!(!sharing.visible_at(ms(500)));
        assert_eq!(sharing.timer, Some(ms(900)));
        assert!(!sharing.visible_at(ms(899)));
        assert!(sharing.visible_at(ms(900)));
    }

    #[test]
    fn it_goes_with_the_last_session() {
        let mut sharing = Sharing::new(true);
        sharing.sessions(2, ms(0));
        assert!(sharing.visible_at(ms(600)));
        sharing.sessions(1, ms(1000));
        assert!(sharing.indicator.visible());
        // `stop-sharing`, or the last application stops: at once, no timer.
        sharing.sessions(0, ms(1001));
        assert!(!sharing.indicator.visible());
        assert_eq!((sharing.repaints, sharing.timer), (2, None));
        // Sharing again waits for the delay again.
        sharing.sessions(1, ms(2000));
        assert!(!sharing.visible_at(ms(2499)));
        assert!(sharing.visible_at(ms(2500)));
    }

    #[test]
    fn the_config_switch_applies_at_once() {
        // Disabled: nothing shows and no timer runs.
        let mut sharing = Sharing::new(false);
        sharing.sessions(1, ms(0));
        assert_eq!(sharing.timer, None);
        assert!(!sharing.visible_at(ms(1000)));
        assert_eq!(sharing.repaints, 0);
        // Enabled by a reload after the delay: it shows at once.
        sharing.reload(true, ms(1000));
        assert!(sharing.indicator.visible());
        assert_eq!(sharing.repaints, 1);
        // Disabled while it shows: it goes at once, sessions or not.
        sharing.reload(false, ms(1200));
        assert!(!sharing.indicator.visible());
        assert_eq!(sharing.repaints, 2);
        // A reload that changes nothing does nothing.
        sharing.reload(false, ms(1300));
        sharing.reload(true, ms(1400));
        sharing.reload(true, ms(1500));
        assert!(sharing.indicator.visible());
        assert_eq!(sharing.repaints, 3);

        // Enabled while it waits: it shows when the delay is over.
        let mut sharing = Sharing::new(false);
        sharing.sessions(1, ms(0));
        sharing.reload(true, ms(200));
        assert_eq!(sharing.timer, Some(ms(500)));
        assert!(!sharing.visible_at(ms(499)));
        assert!(sharing.visible_at(ms(500)));
        // Disabled while it waits: the timer fires for nothing.
        let mut sharing = Sharing::new(true);
        sharing.sessions(1, ms(0));
        sharing.reload(false, ms(200));
        assert!(!sharing.visible_at(ms(10_000)));
        assert_eq!((sharing.repaints, sharing.timer), (0, None));
    }

    #[test]
    fn a_timer_that_could_not_be_armed_is_asked_for_again() {
        let mut indicator = Indicator::default();
        let first = indicator.update(1, true, ms(0));
        assert_eq!(first.arm, Some(DELAY));
        assert_eq!(indicator.update(2, true, ms(10)).arm, None);
        indicator.timer_ended();
        assert_eq!(indicator.update(2, true, ms(100)).arm, Some(ms(400)));
    }

    fn theme() -> Theme {
        Theme::new(&DecorationsConfig::default(), 1)
    }

    fn fills(frame: &Frame) -> Vec<(Rect, [f32; 4])> {
        frame
            .prims
            .iter()
            .filter_map(|prim| match prim {
                Prim::Fill { rect, radii, .. } => Some((*rect, *radii)),
                _ => None,
            })
            .collect()
    }

    fn text(frame: &Frame) -> Option<Rect> {
        frame.prims.iter().find_map(|prim| match prim {
            Prim::Text { rect, .. } => Some(*rect),
            _ => None,
        })
    }

    #[test]
    fn the_pill_sits_in_the_top_right_corner() {
        let theme = theme();
        let host = Size::from((1920, 1080));
        let (frame, origin) = layout(&theme, strings::SHARING, Some(120), host);
        // 13 px text: a 15 px line of the heading style, 6 px above and below it.
        let h = theme.line(TextStyle::Heading) + 2 * PADDING;
        assert_eq!(h, 27);
        assert_eq!(frame.size.h, h);
        assert_eq!(origin, Point::from((host.w - MARGIN - frame.size.w, MARGIN)));
        // Fully rounded, with a 1 px edge.
        let fills = fills(&frame);
        assert_eq!(fills[0], (frame.bounds(), [13.5; 4]));
        assert_eq!(fills[1], (inset(frame.bounds(), 1), [12.5; 4]));
        // The dot is a circle in the left end, as far from the top, bottom and left edges.
        let (dot, radii) = fills[2];
        assert_eq!(dot.size.w, dot.size.h);
        assert_eq!(radii, [dot.size.w as f32 / 2.0; 4]);
        assert_eq!(dot.loc.x, dot.loc.y);
        assert_eq!(dot.loc.y * 2 + dot.size.h, h);
        // The label: after the dot, as wide as asked, as tall as the pill; the pill ends half its
        // height after it.
        let label = text(&frame).unwrap();
        assert!(label.loc.x > dot.loc.x + dot.size.w);
        assert_eq!((label.size.w, label.size.h, label.loc.y), (120, h, 0));
        assert_eq!(frame.size.w, label.loc.x + label.size.w + h / 2);
        for prim in &frame.prims {
            assert!(frame.bounds().contains_rect(prim.rect()), "{prim:?} leaves the pill");
        }
        let keys: HashSet<_> = frame.prims.iter().map(Prim::key).collect();
        assert_eq!(keys.len(), frame.prims.len(), "every part has its own key");
        // Layout is a pure function of the theme, the label and the output.
        assert_eq!((frame.clone(), origin), layout(&theme, strings::SHARING, Some(120), host));
    }

    #[test]
    fn the_dot_is_centred_at_every_font_size() {
        for font_size in [8.0, 10.0, 11.0, 13.0, 14.5, 16.0, 20.0, 24.0] {
            let config = DecorationsConfig {
                font_size,
                ..DecorationsConfig::default()
            };
            let theme = Theme::new(&config, 1);
            let (frame, _) = layout(&theme, strings::SHARING, Some(100), (1280, 720).into());
            let (dot, _) = fills(&frame)[2];
            assert_eq!(dot.loc.y * 2 + dot.size.h, frame.size.h, "at {font_size} px");
            assert!((dot.size.h - frame.size.h / 3).abs() <= 1, "at {font_size} px: {dot:?}");
        }
    }

    #[test]
    fn a_narrow_output_cuts_the_label_short() {
        let theme = theme();
        let host = Size::from((150, 300));
        let (frame, origin) = layout(&theme, strings::SHARING, Some(400), host);
        assert_eq!(frame.size.w, host.w - 2 * MARGIN);
        assert_eq!(origin, Point::from((MARGIN, MARGIN)));
        let label = text(&frame).unwrap();
        assert!(label.size.w < 400 && label.size.w > 0, "{label:?}");
        assert!(frame.bounds().contains_rect(label));
    }

    #[test]
    fn without_fonts_the_pill_is_the_dot() {
        let theme = theme();
        let host = Size::from((1920, 1080));
        let (frame, origin) = layout(&theme, strings::SHARING, None, host);
        assert_eq!(frame.size.w, frame.size.h, "a circle");
        assert_eq!(origin.x + frame.size.w, host.w - MARGIN);
        assert!(text(&frame).is_none());
        let (dot, _) = fills(&frame)[2];
        assert_eq!(dot.loc.x, dot.loc.y, "centred");
    }

    #[test]
    fn the_label_says_what_goes_on() {
        assert_eq!(Announced::of(0, 0), None);
        assert_eq!(Announced::of(2, 0), Some(Announced::Sharing));
        assert_eq!(Announced::of(0, 1), Some(Announced::Control));
        assert_eq!(Announced::of(1, 3), Some(Announced::SharingAndControl));
        let labels = [
            Announced::Sharing.label(),
            Announced::Control.label(),
            Announced::SharingAndControl.label(),
        ];
        assert_eq!(labels, [strings::SHARING, strings::REMOTE_CONTROL, strings::SHARING_AND_CONTROL]);
        assert_eq!(labels.iter().collect::<HashSet<_>>().len(), 3, "each its own");

        // The pill is drawn with the label it is given.
        let theme = theme();
        let (frame, _) = layout(&theme, strings::REMOTE_CONTROL, Some(120), (1920, 1080).into());
        let drawn = frame.prims.iter().find_map(|prim| match prim {
            Prim::Text { text, .. } => Some(text.to_string()),
            _ => None,
        });
        assert_eq!(drawn.as_deref(), Some(strings::REMOTE_CONTROL));
    }

    #[test]
    fn a_new_label_draws_a_visible_pill_again() {
        // Remote control alone counts as a session: the pill shows after the delay.
        let mut sharing = Sharing::new(true);
        assert!(!sharing.indicator.announce(Announced::Control), "hidden: nothing to draw again");
        sharing.sessions(1, ms(0));
        sharing.run(ms(500));
        assert!(sharing.indicator.visible());
        assert_eq!(sharing.indicator.announced(), Announced::Control);
        // The same again is no change; a screencast that joins is.
        assert!(!sharing.indicator.announce(Announced::Control));
        assert!(sharing.indicator.announce(Announced::SharingAndControl));
        assert_eq!(sharing.indicator.announced(), Announced::SharingAndControl);
        // It goes with the last session, and the label is kept for nobody to see.
        sharing.sessions(0, ms(900));
        assert!(!sharing.indicator.visible());
        assert!(!sharing.indicator.announce(Announced::Sharing));
    }
}
