//! The native lock screen (03 §6.11, contract A10, A11, A23): what every output shows while the
//! panel's own lock ([`LockPhase::Internal`](crate::lock::LockPhase)) holds the session, the
//! password field, and its conversation with skarn-auth.
//!
//! # Where it is drawn
//!
//! One surface per output in the panel's **secure band** ([`Band::Secure`], `Place::Cover`), an
//! overlay that no capture contains (L3): a screenshot or screencast of a locked output shows
//! only `[lock] color`. Each is the output's blurred wallpaper (CORE.3's `blurred`, cover-scaled,
//! 15 % darker and under a 25 % black veil; `panel_desktop` without one), the time and date, the
//! user, the password field and a line for what PAM says. All outputs share one state: typing on
//! any keyboard fills the one field every output shows.
//!
//! # Input
//!
//! Nobody holds the keyboard while the lock screen shows (contract A10): its surfaces open with
//! `KeyboardMode::None`, and the key filter hands every physical key that is not a VT switch or a
//! `when-locked` bind straight to [`Skarn::panel_lock_key`] (`KeyAction::LockUi`). Synthetic keys
//! and presses never reach it (the filter and the host drop them). A key goes into the field and
//! is gone: nothing here keeps a copy of what a key typed, not the host's key queue (never used
//! for it) nor a repeat (only BackSpace repeats, and a repeat is a keycode). The field is a
//! [`SecretEdit`], whose one locked page moves into the [`Secret`](skarn_panel_proto::Secret)
//! sent to skarn-auth; it is zeroed on submit, on Escape, at the unlock and after
//! [`IDLE_CLEAR`] without a key.
//!
//! # The conversation (01 §6.5)
//!
//! Enter sends the field as a new attempt ([`Skarn::panel_unlock`]); while it runs the field is
//! disabled and shows a spinner. PAM may ask something more (a second factor): its prompt becomes
//! the placeholder and Enter answers it ([`Skarn::panel_unlock_respond`]). What PAM says goes on
//! the line under the field. `Unlocked` for the current attempt ends the lock
//! ([`Skarn::unlock_internal`]); nothing else does. A wrong password clears the field and shakes
//! it; a service that restarts or cannot be reached leaves the session locked, and says so.
//!
//! # Locking
//!
//! [`Skarn::lock_internal`] locks from anywhere: the `lock` action and `Super+L`, the idle timer
//! ([`super::idle`]), logind's `Lock` ([`PanelEvent::LockRequested`]) and the sleep lock
//! ([`PanelEvent::SleepImminent`], answered with `panel_sleep_lock_ready` once locked or refused,
//! A11). A lock skarn-auth could not open is refused with a log line and a notification.

use std::{collections::BTreeMap, time::Duration};

use skarn_panel_proto::{auth::Service as AuthService, auth::UnlockOutcome, panel::ServiceState};
use smithay::{
    input::{keyboard::Keycode, keyboard::Keysym, pointer::CursorIcon},
    reexports::calloop::{
        timer::{TimeoutAction, Timer},
        RegistrationToken,
    },
    utils::{Logical, Size},
};
use tracing::{debug, info, warn};

use super::{
    component::{PanelUi, UiSurface, World},
    core::{auth::AttemptId, images, PanelEvent, UnlockEvent},
    host::{AnchorSpec, Band, Place, ShellHost, ShellId, SurfaceSpec},
    strings,
    theme::PanelText,
};
use crate::{
    config::Config,
    decor::Rgba,
    lock::{LockReason, PhaseKind},
    portal::notify::{Notification, NotifyActions, Urgency},
    state::Skarn,
    ui::{
        kit::{
            layout::LayoutCx,
            measure::TextMeasure,
            rect, text, widget_id,
            widgets::entry::{SecretEdit, SecretKey},
            Align, Fit, Font, Frame, ImageKey, ImageStyle, WidgetId, LINE_HEIGHT_SCALE,
        },
        RepeatInfo, UiKey,
    },
};

/// How long the field keeps what was typed without a key: then it is zeroed ([AP] §4.6).
pub const IDLE_CLEAR: Duration = Duration::from_secs(30);

/// How long a wrong password shakes the field, and how far (logical pixels).
const SHAKE: Duration = Duration::from_millis(200);
const SHAKE_PX: f64 = 8.0;

/// The field: 340 × 46, a pill (Q `modules/LockContent.qml`).
const FIELD_W: i32 = 340;
const FIELD_H: i32 = 46;
/// The column's spacing, and the room between the date and the user.
const SPACING: i32 = 16;
const GAP_USER: i32 = 40;
/// The room between the field, the Caps Lock line and PAM's line.
const GAP_LINES: i32 = 8;
/// The field's inner margin, and its glyph's room.
const FIELD_PAD: i32 = 16;
const FIELD_GLYPH: i32 = 20;
/// The widest the line under the field gets (it is centred).
const MESSAGE_W: i32 = 640;

/// The wallpaper behind the lock screen: 85 % bright, under 25 % black (03 §6.11.2).
const IMAGE_OPACITY: u8 = 217;
const VEIL: Rgba = Rgba::rgba(0, 0, 0, 64);
const BLACK: Rgba = Rgba::rgb(0, 0, 0);
/// A primitive that keeps its place without drawing (the caret while the field is disabled).
const CLEAR: Rgba = Rgba::rgba(0, 0, 0, 0);

/// Nerd Font glyphs: the user, the lock, the spinner while an attempt runs.
const USER_GLYPH: &str = "\u{f007}";
const LOCK_GLYPH: &str = "\u{f023}";
const SPINNER_GLYPH: &str = "\u{f110}";

/// The lock screen's widgets.
pub const BACKGROUND: WidgetId = widget_id("lock/background");
pub const CLOCK: WidgetId = widget_id("lock/clock");
pub const DATE: WidgetId = widget_id("lock/date");
pub const USER: WidgetId = widget_id("lock/user");
pub const FIELD: WidgetId = widget_id("lock/field");
pub const CAPS: WidgetId = widget_id("lock/caps");
pub const MESSAGE: WidgetId = widget_id("lock/message");

/// Where the conversation with skarn-auth stands.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Conversation {
    /// Nothing in flight: Enter starts an attempt.
    #[default]
    Idle,
    /// An attempt runs: the field is disabled until its result.
    Checking(AttemptId),
    /// PAM asked something more of this attempt: Enter answers it.
    Prompt(AttemptId),
}

impl Conversation {
    fn attempt(self) -> Option<AttemptId> {
        match self {
            Conversation::Idle => None,
            Conversation::Checking(attempt) | Conversation::Prompt(attempt) => Some(attempt),
        }
    }
}

/// What skarn-auth can do for the field now (03 §6.11.6).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AuthView {
    /// Connected, PAM ready.
    #[default]
    Ready,
    /// Starting or restarting: the field waits for it.
    Restarting,
    /// It cannot check passwords (missing, given up on, PAM unavailable): the session stays
    /// locked, and a text console is the way out.
    Unavailable,
}

/// The line under the field.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Line {
    text: String,
    error: bool,
}

/// The lock screen's state, one for every output (see the module documentation).
#[derive(Debug, Default)]
pub struct LockScreen {
    /// The native lock this screen belongs to; 0 while none holds the session.
    generation: u64,
    /// Each output's blurred wallpaper, as last looked up.
    backgrounds: BTreeMap<String, Option<ImageKey>>,
    field: SecretEdit,
    conversation: Conversation,
    /// PAM's prompt, without its colon ("Password" until PAM asks something else).
    placeholder: String,
    line: Option<Line>,
    /// An information line PAM gave the attempt that unlocked ("Your password has expired"):
    /// told as a notification once the screen is gone.
    unlock_info: Option<String>,
    auth: AuthView,
    /// `[lock] recovery` ran for this generation.
    recovery_ran: u64,
    caps_lock: bool,
    /// The login name.
    user: String,
    /// When the field last shook (a wrong password), on the compositor's clock.
    shake: Option<Duration>,
    /// When the last key went into the field, and the timer that zeroes it after
    /// [`IDLE_CLEAR`].
    typed: Option<Duration>,
    clear_timer: Option<RegistrationToken>,
    /// BackSpace held: its repeat's serial and keycode.
    repeat: Option<(u64, Keycode)>,
    repeats: u64,
    /// The time and date shown, for the minute's tick.
    shown: String,
    /// The lock screen hears nothing of the core's events: the tests of the core's sleep lock
    /// alone (S2 CORE.5), which play the part of the UI themselves.
    #[cfg(test)]
    pub(crate) deaf: bool,
}

/// The height of a line of `font`, as the text renderer draws it.
fn line_height(font: Font) -> i32 {
    (font.size * LINE_HEIGHT_SCALE).ceil().max(1.0) as i32
}

/// The login name: `$USER`, else the password database's entry for the running uid.
fn login_name() -> String {
    if let Some(user) = std::env::var("USER").ok().filter(|user| !user.is_empty()) {
        return user;
    }
    let uid = rustix::process::getuid().as_raw();
    let mut buffer = vec![0u8; 4096];
    let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
    let mut found: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: every pointer is to a live local of the size given; `getpwuid_r` writes the entry's
    // strings into `buffer` and points `found` at `entry` or leaves it null.
    let status = unsafe { libc::getpwuid_r(uid, &mut entry, buffer.as_mut_ptr().cast(), buffer.len(), &mut found) };
    if status != 0 || found.is_null() || entry.pw_name.is_null() {
        return uid.to_string();
    }
    // SAFETY: `pw_name` points into `buffer`, NUL-terminated by `getpwuid_r`.
    unsafe { std::ffi::CStr::from_ptr(entry.pw_name) }
        .to_string_lossy()
        .into_owned()
}

/// PAM's prompt as the field's placeholder: without its trailing colon and spaces; "Password"
/// for an empty one.
pub fn placeholder(prompt: &str) -> String {
    let trimmed = prompt.trim().trim_end_matches(':').trim_end();
    if trimmed.is_empty() {
        strings::LOCK_PASSWORD.to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// How far the field is moved `since` its shake began: three swings that fade out over
/// [`SHAKE`], none after.
pub fn shake_offset(since: Duration) -> i32 {
    if since >= SHAKE {
        return 0;
    }
    let p = since.as_secs_f64() / SHAKE.as_secs_f64();
    (SHAKE_PX * (1.0 - p) * (p * 6.0 * std::f64::consts::PI).sin()).round() as i32
}

impl LockScreen {
    /// Whether a native lock is shown.
    pub fn shown(&self) -> bool {
        self.generation != 0
    }

    /// How many chars the field holds (the dots every output shows).
    pub fn dots(&self) -> usize {
        self.field.chars()
    }

    /// Whether the field takes keys now: an attempt is not running and skarn-auth can take one.
    fn accepts(&self) -> bool {
        !matches!(self.conversation, Conversation::Checking(_)) && self.auth == AuthView::Ready
    }

    /// The clock's and the date's text at `world`'s time (nothing while the offset is unknown).
    fn time_and_date(world: &World) -> (String, String) {
        if world.wall.provisional {
            return (String::new(), String::new());
        }
        let local = world.wall.local();
        (local.format("%H:%M").to_string(), strings::lock_date(local.date()))
    }

    /// The wall clock ticked: whether the time or the date shown changed.
    pub fn wall_changed(&mut self, world: &World) -> bool {
        if !self.shown() {
            return false;
        }
        let (time, date) = Self::time_and_date(world);
        let shown = format!("{time} {date}");
        let changed = shown != self.shown;
        self.shown = shown;
        changed
    }

    /// A new lock begins: nothing of an earlier one is left.
    fn reset(&mut self, generation: u64, caps_lock: bool) {
        self.field.clear();
        self.generation = generation;
        self.conversation = Conversation::Idle;
        self.placeholder = strings::LOCK_PASSWORD.to_owned();
        self.line = None;
        self.unlock_info = None;
        self.caps_lock = caps_lock;
        self.shake = None;
        self.typed = None;
        self.repeat = None;
        self.shown.clear();
        if self.user.is_empty() {
            self.user = login_name();
        }
    }

    /// The monotonic instant the surface changes at next: the shake's frames.
    pub fn next_change(&self, now: Duration) -> Option<Duration> {
        let shake = self.shake?;
        (now < shake + SHAKE).then_some(now + Duration::from_millis(1))
    }

    /// The anchors of `output`'s surface (A13, 04 §2.2): the surface, the field (its label the
    /// dot count, never the text), the clock, and PAM's line and the Caps Lock hint while they
    /// show.
    pub fn anchors(&self, world: &World) -> Vec<AnchorSpec> {
        let (time, _) = Self::time_and_date(world);
        let mut anchors = vec![
            AnchorSpec::surface("lock"),
            AnchorSpec::widget("lock:field", FIELD).label(self.dots().to_string()),
            AnchorSpec::widget("lock:clock", CLOCK).label(time),
        ];
        if let Some(line) = &self.line {
            anchors.push(AnchorSpec::widget("lock:error", MESSAGE).label(line.text.clone()));
        }
        if self.caps_lock {
            anchors.push(AnchorSpec::widget("lock:caps", CAPS).label(strings::CAPS_LOCK_ON));
        }
        anchors
    }

    /// The placeholder the field shows while it is empty.
    fn field_placeholder(&self) -> &str {
        match self.auth {
            AuthView::Ready => &self.placeholder,
            AuthView::Restarting => strings::LOCK_RESTARTING,
            AuthView::Unavailable => strings::LOCK_UNAVAILABLE_FIELD,
        }
    }

    /// The line under the field: what PAM said, else why the field cannot take a password.
    fn message(&self) -> Option<(String, bool)> {
        if self.auth == AuthView::Unavailable {
            return Some((strings::LOCK_UNAVAILABLE.to_owned(), true));
        }
        self.line.as_ref().map(|line| (line.text.clone(), line.error))
    }

    /// `output`'s lock screen at `size` (the whole output).
    pub fn layout(&self, output: &str, world: &World, size: Size<i32, Logical>, lcx: &mut LayoutCx<'_, '_>) -> Frame {
        let theme = &world.theme;
        let mut frame = Frame::new(size);
        let whole = rect(0, 0, size.w, size.h);
        match self.backgrounds.get(output).copied().flatten() {
            Some(image) => {
                frame.fill((BACKGROUND, 0), whole, BLACK, [0.0; 4]);
                let style = ImageStyle {
                    fit: Fit::Cover,
                    opacity: IMAGE_OPACITY,
                    ..ImageStyle::default()
                };
                frame.image((BACKGROUND, 1), whole, image, style);
                frame.fill((BACKGROUND, 2), whole, VEIL, [0.0; 4]);
            }
            None => frame.fill((BACKGROUND, 0), whole, theme.desktop, [0.0; 4]),
        }

        let clock_font = Font {
            bold: true,
            ..theme.font(PanelText::Display(120))
        };
        let date_font = theme.font(PanelText::Display(22));
        let user_font = theme.font(PanelText::Display(14));
        let user_glyph_font = theme.font(PanelText::GlyphSmall);
        let body = theme.font(PanelText::Body);
        let caption = theme.font(PanelText::Caption);
        let heights = [
            line_height(clock_font),
            SPACING,
            line_height(date_font),
            GAP_USER,
            line_height(user_font),
            SPACING,
            FIELD_H,
            GAP_LINES,
            line_height(caption),
            GAP_LINES,
            line_height(body),
        ];
        let mut y = ((size.h - heights.iter().sum::<i32>()) / 2).max(0);
        let mut take = |h: i32| {
            let top = y;
            y += h;
            top
        };

        let (time, date) = Self::time_and_date(world);
        let row = |top: i32, h: i32| rect(0, top, size.w, h);
        let measure: &mut TextMeasure<'_> = &mut *lcx.measure;
        let top = take(heights[0]);
        frame.text(
            (CLOCK, 0),
            row(top, heights[0]),
            &time,
            clock_font,
            theme.text,
            Align::Centre,
        );
        take(heights[1]);
        let top = take(heights[2]);
        frame.text(
            (DATE, 0),
            row(top, heights[2]),
            &date,
            date_font,
            theme.subtext,
            Align::Centre,
        );
        take(heights[3]);

        // The user: the glyph and the name, centred together.
        let top = take(heights[4]);
        let name_w = measure.width(&self.user, user_font);
        let glyph_w = measure.width(USER_GLYPH, user_glyph_font);
        let pair = glyph_w + 8 + name_w;
        let x = (size.w - pair) / 2;
        let h = heights[4];
        frame.text(
            (USER, 0),
            rect(x, top, glyph_w, h),
            USER_GLYPH,
            user_glyph_font,
            theme.subtext,
            Align::Start,
        );
        frame.text(
            (USER, 1),
            rect(x + glyph_w + 8, top, name_w, h),
            &self.user,
            user_font,
            theme.text,
            Align::Start,
        );
        take(heights[5]);

        // The field: a pill, the lock (or the spinner), the dots or the placeholder, the caret.
        let top = take(heights[6]);
        let shake = self
            .shake
            .map_or(0, |shake| shake_offset(lcx.now.saturating_sub(shake)));
        let field = rect((size.w - FIELD_W) / 2 + shake, top, FIELD_W, FIELD_H);
        let ready = self.accepts();
        let radius = (FIELD_H / 2) as f32;
        // A 1 px edge (the accent while it takes keys) round the popups' background, which is
        // at least 90 % opaque so the edge shows only as an edge.
        let border = if ready { theme.accent } else { theme.border };
        frame.fill((FIELD, 0), field, border, [radius; 4]);
        let inside = rect(field.loc.x + 1, field.loc.y + 1, FIELD_W - 2, FIELD_H - 2);
        frame.fill((FIELD, 1), inside, theme.popup, [radius - 1.0; 4]);
        let glyph = match self.conversation {
            Conversation::Checking(_) => SPINNER_GLYPH,
            _ => LOCK_GLYPH,
        };
        let glyph_font = theme.font(PanelText::Glyph);
        let text_line = line_height(body);
        let glyph_rect = rect(field.loc.x + FIELD_PAD, field.loc.y, FIELD_GLYPH, FIELD_H);
        frame.text((FIELD, 2), glyph_rect, glyph, glyph_font, theme.subtext, Align::Centre);
        let text_x = field.loc.x + FIELD_PAD + FIELD_GLYPH + 10;
        let line = rect(
            text_x,
            field.loc.y + (FIELD_H - text_line) / 2,
            (field.loc.x + FIELD_W - FIELD_PAD - text_x).max(0),
            text_line,
        );
        let dots = self.dots().min(usize::from(text::MAX_DOTS));
        frame.dots((FIELD, 3), line, dots, body, theme.text, Align::Start);
        if dots == 0 {
            frame.text(
                (FIELD, 4),
                line,
                self.field_placeholder(),
                body,
                theme.subtext,
                Align::Start,
            );
        }
        let caret_x = match dots {
            0 => 0,
            n => (measure.width(&text::DOT.repeat(n), body) - 1).max(0),
        };
        let caret = rect(
            (line.loc.x + caret_x).min(line.loc.x + line.size.w.max(1) - 1),
            line.loc.y,
            1,
            line.size.h,
        );
        frame.fill((FIELD, 5), caret, if ready { theme.text } else { CLEAR }, [0.0; 4]);
        frame.hit(FIELD, field, CursorIcon::Text);
        take(heights[7]);

        let top = take(heights[8]);
        if self.caps_lock {
            let caps = row(top, heights[8]);
            frame.text(
                (CAPS, 0),
                caps,
                strings::CAPS_LOCK_ON,
                caption,
                theme.neutral,
                Align::Centre,
            );
        }
        take(heights[9]);
        let top = take(heights[10]);
        if let Some((text, error)) = self.message() {
            let w = MESSAGE_W.min(size.w - 2 * SPACING).max(0);
            let colour = if error { theme.negative } else { theme.subtext };
            let message = rect((size.w - w) / 2, top, w, heights[10]);
            frame.text((MESSAGE, 0), message, &text, body, colour, Align::Centre);
        }
        frame
    }
}

impl LockScreen {
    /// The preview's lock screen (`panel-lock`, 04 §2.5): `user`'s, over `background` on
    /// `output`, one wrong attempt shown.
    pub(crate) fn fixture(output: &str, user: &str, background: Option<ImageKey>) -> LockScreen {
        let mut lock = LockScreen {
            generation: 1,
            user: user.to_owned(),
            placeholder: strings::LOCK_PASSWORD.to_owned(),
            line: Some(Line {
                text: strings::LOCK_WRONG.to_owned(),
                error: true,
            }),
            ..LockScreen::default()
        };
        lock.backgrounds.insert(output.to_owned(), background);
        lock
    }

    /// Types `c` into the field, as a key would (the preview's damage check; never a password).
    pub(crate) fn type_char(&mut self, c: char) -> bool {
        self.field.apply(SecretKey::Insert(c))
    }
}

impl PanelUi {
    /// The lock screen's surfaces, with their outputs.
    pub(crate) fn lock_surfaces(&self) -> Vec<(ShellId, String)> {
        self.surfaces
            .iter()
            .filter_map(|(id, surface)| match surface {
                UiSurface::Lock(output) => Some((*id, output.clone())),
                _ => None,
            })
            .collect()
    }

    /// Every lock surface is laid out again.
    pub(crate) fn bump_lock(&mut self, host: &mut ShellHost) {
        for (id, _) in self.lock_surfaces() {
            self.bump(host, id);
        }
    }
}

impl Skarn {
    /// Brings the lock screen in line with the lock (from every `panel_apply`, and from the lock's
    /// own changes): a surface on every output while the native lock holds the session, none
    /// otherwise; the blurred wallpapers; what skarn-auth can do. Cheap when nothing changed.
    pub(crate) fn panel_lock_sync(&mut self) {
        if self.panel.stand_in.is_some() {
            return;
        }
        let internal = self.lock.phase() == PhaseKind::Internal;
        if !internal {
            if self.panel.ui.lock.shown() {
                self.panel_lock_close();
            }
            return;
        }
        let generation = self.lock.generation();
        if self.panel.ui.lock.generation != generation {
            let caps = self.panel_caps_lock();
            // An attempt of an earlier lock is of no use to this one.
            if let Some(attempt) = self.panel.ui.lock.conversation.attempt() {
                self.panel_unlock_cancel(attempt);
            }
            self.panel_lock_disarm();
            self.panel.ui.lock.reset(generation, caps);
            let panel = &mut self.panel;
            panel.ui.lock.wall_changed(&panel.ui.world);
            panel.ui.bump_lock(&mut panel.host);
        }

        // A surface on every output, in the secure band.
        let outputs: Vec<smithay::output::Output> = self.space.outputs().cloned().collect();
        let now: Duration = self.clock.now().into();
        let open = self.panel.ui.lock_surfaces();
        for output in &outputs {
            let name = output.name();
            if open.iter().any(|(_, on)| *on == name) {
                continue;
            }
            let spec = SurfaceSpec::new(Band::Secure, &name, Place::Cover);
            let id = self.panel.host.open(spec, now);
            let ui = &mut self.panel.ui;
            ui.surfaces.insert(id, UiSurface::Lock(name));
            ui.bump(&mut self.panel.host, id);
        }

        // The blurred wallpapers (CORE.3, A23), asked again when the store evicted one.
        let mut changed = false;
        let mut wanted = Vec::new();
        for output in &outputs {
            let blurred = self.panel_wallpaper(output).blurred;
            if let Some(id) = blurred {
                if self.decorations.images().get(images::key(id)).is_none() {
                    wanted.push(id);
                }
            }
            let key = blurred.map(images::key);
            let known = self.panel.ui.lock.backgrounds.insert(output.name(), key);
            changed |= known != Some(key);
        }
        if !wanted.is_empty() {
            self.panel_want_images(&wanted);
        }

        // What skarn-auth can do now.
        let auth = self.panel_lock_auth_view();
        let lock = &mut self.panel.ui.lock;
        if lock.auth != auth {
            info!(?auth, "the lock screen's authentication");
            lock.auth = auth;
            changed = true;
            if auth != AuthView::Ready {
                // The field waits: what it held goes.
                lock.field.clear();
            }
        }
        let recovery = auth == AuthView::Unavailable && lock.recovery_ran != generation;
        if recovery {
            lock.recovery_ran = generation;
        }
        if changed {
            let panel = &mut self.panel;
            panel.ui.bump_lock(&mut panel.host);
        }
        if recovery {
            warn!("skarn-auth cannot unlock the lock screen: switch to a text console to recover");
            if let Some(recovery) = self.config.lock.recovery.clone() {
                info!(command = %recovery, "starting [lock] recovery");
                self.spawn(&recovery);
            }
        }
    }

    /// What skarn-auth can do for the field (03 §6.11.6).
    fn panel_lock_auth_view(&self) -> AuthView {
        let auth = &self.panel.core.auth;
        if !self.panel_can_lock() {
            AuthView::Unavailable
        } else if auth.connected() && auth.services.get(&AuthService::Pam) == Some(&ServiceState::Ready) {
            AuthView::Ready
        } else {
            AuthView::Restarting
        }
    }

    /// The native lock ended (or a locker took over): the surfaces close and the field is zeroed.
    fn panel_lock_close(&mut self) {
        if let Some(attempt) = self.panel.ui.lock.conversation.attempt() {
            self.panel_unlock_cancel(attempt);
        }
        self.panel_lock_disarm();
        for (id, _) in self.panel.ui.lock_surfaces() {
            self.panel.host.close(id);
            self.panel.ui.forget(id);
        }
        let lock = &mut self.panel.ui.lock;
        lock.field.clear();
        lock.generation = 0;
        lock.conversation = Conversation::Idle;
        lock.line = None;
        lock.backgrounds.clear();
        lock.shake = None;
        lock.typed = None;
        lock.repeat = None;
        if let Some(info) = lock.unlock_info.take() {
            let notification = Notification {
                app_name: "Skarn".into(),
                app_icon: "system-lock-screen".into(),
                summary: info,
                body: String::new(),
                image: None,
                file: None,
                actions: NotifyActions::empty(),
                urgency: Urgency::Normal,
                timeout_ms: -1,
            };
            if let Err(err) = self.notify(notification) {
                debug!("PAM's line of the unlock is not shown: {err}");
            }
        }
    }

    /// The timers the lock screen armed go.
    fn panel_lock_disarm(&mut self) {
        if let Some(token) = self.panel.ui.lock.clear_timer.take() {
            self.handle.remove(token);
        }
        self.panel.ui.lock.repeat = None;
    }

    /// Whether Caps Lock is on, as the keyboard has it.
    fn panel_caps_lock(&self) -> bool {
        self.seat
            .get_keyboard()
            .is_some_and(|keyboard| keyboard.modifier_state().caps_lock)
    }

    /// The core's events for the lock (L39): logind's `Lock`, the sleep notice, and the unlock
    /// attempts' prompts and results.
    pub(crate) fn panel_lock_events(&mut self, events: &[PanelEvent]) {
        #[cfg(test)]
        if self.panel.ui.lock.deaf {
            return;
        }
        for event in events {
            match event {
                PanelEvent::LockRequested => {
                    info!("logind asks the session to lock");
                    self.lock_internal(LockReason::Logind);
                }
                PanelEvent::SleepImminent { cookie } => {
                    // Locked (or refused) first; the answer goes once every output shows the
                    // lock, at once when refused (A11).
                    self.lock_internal(LockReason::Sleep);
                    self.panel_sleep_lock_ready(*cookie);
                }
                PanelEvent::Unlock(event) => self.panel_lock_unlock_event(event),
                _ => {}
            }
        }
    }

    /// What skarn-auth said of an attempt; an attempt that is not the field's is not its
    /// business.
    fn panel_lock_unlock_event(&mut self, event: &UnlockEvent) {
        let now: Duration = self.clock.now().into();
        let lock = &mut self.panel.ui.lock;
        let current = lock.conversation.attempt();
        let attempt = match event {
            UnlockEvent::Prompt { attempt, .. }
            | UnlockEvent::Info { attempt, .. }
            | UnlockEvent::Result { attempt, .. }
            | UnlockEvent::TimedOut { attempt } => *attempt,
        };
        if current != Some(attempt) || !lock.shown() {
            debug!(attempt = attempt.0, "an unlock attempt that is not the lock screen's");
            return;
        }
        let generation = lock.generation;
        let mut unlock = false;
        match event {
            UnlockEvent::Prompt { text, .. } => {
                // A second prompt (a code): the field takes its answer. Its `echo` is not
                // honoured: the field shows dots whatever PAM asks.
                lock.conversation = Conversation::Prompt(attempt);
                lock.placeholder = placeholder(text);
                lock.field.clear();
            }
            UnlockEvent::Info { error, text, .. } => {
                if !error {
                    lock.unlock_info = Some(text.clone());
                }
                lock.line = Some(Line {
                    text: text.clone(),
                    error: *error,
                });
            }
            UnlockEvent::Result { outcome, .. } => {
                lock.conversation = Conversation::Idle;
                lock.placeholder = strings::LOCK_PASSWORD.to_owned();
                lock.field.clear();
                match outcome {
                    UnlockOutcome::Unlocked => {
                        lock.line = None;
                        unlock = true;
                    }
                    UnlockOutcome::Wrong => {
                        lock.line = Some(Line {
                            text: strings::LOCK_WRONG.to_owned(),
                            error: true,
                        });
                        lock.shake = Some(now);
                    }
                    UnlockOutcome::Error(text) => {
                        lock.line = Some(Line {
                            text: text.clone(),
                            error: true,
                        });
                    }
                    UnlockOutcome::ServiceRestarting => {
                        lock.line = Some(Line {
                            text: strings::LOCK_RESTARTING.to_owned(),
                            error: true,
                        });
                    }
                }
                if !unlock {
                    lock.unlock_info = None;
                }
            }
            UnlockEvent::TimedOut { .. } => {
                lock.conversation = Conversation::Idle;
                lock.placeholder = strings::LOCK_PASSWORD.to_owned();
                lock.field.clear();
                lock.unlock_info = None;
                lock.line = Some(Line {
                    text: strings::LOCK_TIMED_OUT.to_owned(),
                    error: true,
                });
            }
        }
        if unlock {
            info!(attempt = attempt.0, "PAM said yes: the lock screen unlocks");
            if self.unlock_internal(generation) {
                self.panel_lock_sync();
            }
            return;
        }
        let panel = &mut self.panel;
        panel.ui.bump_lock(&mut panel.host);
        self.panel_host_flush();
    }

    /// A physical key while the lock screen shows (`KeyAction::LockUi`, contract A10): it types
    /// into the field, deletes, clears it (Escape, Ctrl+U, Ctrl+BackSpace) or submits it (Enter).
    /// Any key wakes the outputs before it gets here (S1's wake rule).
    pub(crate) fn panel_lock_key(&mut self, key: UiKey) {
        self.panel.ui.lock.repeat = None;
        if self.lock.phase() != PhaseKind::Internal || !self.panel.ui.lock.shown() {
            return;
        }
        let caps = self.panel_caps_lock();
        let now: Duration = self.clock.now().into();
        let lock = &mut self.panel.ui.lock;
        let mut changed = std::mem::replace(&mut lock.caps_lock, caps) != caps;
        let (mut cancel, mut submit, mut typed) = (None, false, None);
        if key.modified == Keysym::Escape {
            changed |= !lock.field.is_empty();
            lock.field.clear();
            if let Conversation::Prompt(attempt) = lock.conversation {
                // Esc on a second prompt gives the attempt up: its result still comes.
                cancel = Some(attempt);
            }
        } else {
            match SecretEdit::key(&key) {
                Some(SecretKey::Submit) => submit = true,
                Some(edit) if lock.accepts() => {
                    changed |= lock.field.apply(edit);
                    lock.typed = Some(now);
                    typed = Some(edit);
                }
                _ => {}
            }
        }
        if let Some(attempt) = cancel {
            self.panel_unlock_cancel(attempt);
        }
        if submit {
            self.panel_lock_submit();
            changed = true;
        }
        if let Some(edit) = typed {
            if edit == SecretKey::Backspace {
                self.panel_lock_repeat(key.keycode);
            }
            self.panel_lock_arm_clear();
        }
        if changed {
            let panel = &mut self.panel;
            panel.ui.bump_lock(&mut panel.host);
            self.panel_host_flush();
        }
    }

    /// A key whose press went to the lock screen came up: BackSpace stops repeating, and Caps
    /// Lock's hint follows the keyboard (xkb unlocks Caps Lock as its key comes up).
    pub(crate) fn panel_lock_key_released(&mut self, keycode: Keycode) {
        let caps = self.panel_caps_lock();
        let lock = &mut self.panel.ui.lock;
        lock.repeat.take_if(|(_, held)| *held == keycode);
        if lock.shown() && std::mem::replace(&mut lock.caps_lock, caps) != caps {
            let panel = &mut self.panel;
            panel.ui.bump_lock(&mut panel.host);
            self.panel_host_flush();
        }
    }

    /// Enter: the field goes to skarn-auth as a new attempt, or as the answer to PAM's prompt.
    /// Nothing while an attempt runs, while skarn-auth cannot take one, or with nothing typed for
    /// a password.
    fn panel_lock_submit(&mut self) {
        let lock = &mut self.panel.ui.lock;
        if !lock.accepts() {
            return;
        }
        let conversation = lock.conversation;
        if conversation == Conversation::Idle && lock.field.is_empty() {
            return;
        }
        let taken = lock.field.take();
        lock.line = None;
        lock.typed = None;
        let secret = match taken {
            Ok(secret) => secret,
            Err(err) => {
                warn!("the password cannot be sent: {err}");
                return;
            }
        };
        let attempt = match conversation {
            Conversation::Prompt(attempt) => {
                self.panel_unlock_respond(attempt, secret);
                attempt
            }
            _ => self.panel_unlock(secret),
        };
        self.panel.ui.lock.conversation = Conversation::Checking(attempt);
    }

    /// BackSpace went down: it deletes again at the keyboard's rate while held. The repeat holds
    /// the keycode only, never what a key typed.
    fn panel_lock_repeat(&mut self, keycode: Keycode) {
        let general = &self.config.general;
        let repeat = RepeatInfo::new(general.repeat_delay, general.repeat_rate);
        let Some(interval) = repeat.interval else {
            return;
        };
        let lock = &mut self.panel.ui.lock;
        lock.repeats += 1;
        let serial = lock.repeats;
        lock.repeat = Some((serial, keycode));
        let inserted = self
            .handle
            .insert_source(Timer::from_duration(repeat.delay), move |_, _, state: &mut Skarn| {
                let lock = &mut state.panel.ui.lock;
                if lock.repeat.map(|(held, _)| held) != Some(serial) || !lock.accepts() {
                    return TimeoutAction::Drop;
                }
                if !lock.field.apply(SecretKey::Backspace) {
                    lock.repeat = None;
                    return TimeoutAction::Drop;
                }
                let panel = &mut state.panel;
                panel.ui.bump_lock(&mut panel.host);
                state.panel_host_flush();
                TimeoutAction::ToDuration(interval)
            });
        if let Err(err) = inserted {
            warn!("BackSpace held on the lock screen does not repeat: {}", err.error);
        }
    }

    /// Arms the timer that zeroes the field [`IDLE_CLEAR`] after its last key.
    fn panel_lock_arm_clear(&mut self) {
        if self.panel.ui.lock.clear_timer.is_some() {
            return;
        }
        let inserted = self
            .handle
            .insert_source(Timer::from_duration(IDLE_CLEAR), |_, _, state: &mut Skarn| {
                let now: Duration = state.clock.now().into();
                let lock = &mut state.panel.ui.lock;
                match lock.typed {
                    Some(typed) if now < typed + IDLE_CLEAR => TimeoutAction::ToDuration(typed + IDLE_CLEAR - now),
                    _ => {
                        lock.clear_timer = None;
                        lock.typed = None;
                        if !lock.field.is_empty() && !matches!(lock.conversation, Conversation::Checking(_)) {
                            debug!("the lock screen's field was left alone: zeroed");
                            lock.field.clear();
                            let panel = &mut state.panel;
                            panel.ui.bump_lock(&mut panel.host);
                            state.panel_host_flush();
                        }
                        TimeoutAction::Drop
                    }
                }
            });
        match inserted {
            Ok(token) => self.panel.ui.lock.clear_timer = Some(token),
            Err(err) => warn!("the lock screen's field is not zeroed after a while: {}", err.error),
        }
    }

    /// Locking was refused (contract A11): one log line and a notification; the session stays
    /// unlocked.
    pub(crate) fn panel_lock_refused(&mut self, reason: LockReason) {
        warn!(%reason, "locking is refused: skarn-auth cannot check passwords");
        let notification = Notification {
            app_name: "Skarn".into(),
            app_icon: "system-lock-screen".into(),
            summary: strings::LOCKING_UNAVAILABLE.into(),
            body: strings::LOCKING_UNAVAILABLE_BODY.into(),
            image: None,
            file: None,
            actions: NotifyActions::empty(),
            urgency: Urgency::Normal,
            timeout_ms: -1,
        };
        if let Err(err) = self.notify(notification) {
            debug!("the refused lock is not notified: {err}");
        }
    }

    /// `[general] panel = false` while the lock screen holds the session waits for the unlock
    /// (04 §1.6): the lock screen is the panel's, and so is skarn-auth, which alone opens it. The
    /// config to apply in place of `old` → `new`, with the panel kept on, when that is so.
    pub(crate) fn panel_lock_defers(&self, old: &Config, new: &Config) -> Option<(Config, Config)> {
        if self.lock.phase() != PhaseKind::Internal || !self.panel.enabled {
            return None;
        }
        if old.general.panel && new.general.panel {
            return None;
        }
        if !new.general.panel {
            info!("[general] panel = false: the panel stays until the lock screen is unlocked");
        }
        let (mut old, mut new) = (old.clone(), new.clone());
        old.general.panel = true;
        new.general.panel = true;
        Some((old, new))
    }

    /// The session was unlocked: a `[general] panel = false` that waited for it applies now.
    pub(crate) fn panel_lock_apply_deferred(&mut self) {
        if !self.panel.enabled || self.config.general.panel {
            return;
        }
        info!("the session is unlocked: the panel switches off");
        let config = self.config.clone();
        let mut old = config.clone();
        old.general.panel = true;
        self.apply_panel_config(&old, &config);
    }
}

#[cfg(test)]
mod tests;
