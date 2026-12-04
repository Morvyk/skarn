//! What libinput is told about each pointing device.
//!
//! Three places say it, the later winning key by key:
//!
//! 1. `[input]` for mice and everything else that moves the pointer (trackballs, trackpoints),
//! 2. `[input.touchpad]` instead of it for touchpads, which want other defaults (tapping,
//!    libinput's adaptive acceleration) and have settings a mouse has not,
//! 3. `[input.devices."<name>"]` for one device, by the name libinput gives it (`skarn msg
//!    input-devices`), over whichever of the two applies to it.
//!
//! [`device_settings`] makes one [`DeviceSettings`] of them, and [`apply_device_settings`] hands
//! it to libinput, asking the device first whether it has the setting at all: a mouse has no
//! tapping, a touchscreen no acceleration, and libinput answers a setting a device lacks with an
//! error. A key left out where "the device's own default" is a value (`scroll_method`,
//! `click_method`, `middle_emulation`) puts that default back, so that taking a line out of the
//! file undoes it on reload.
//!
//! A touchpad is a device libinput can tap on (`config_tap_finger_count() > 0`), which is how
//! every compositor tells them from mice: libinput has no other word for it.
//!
//! `scroll_factor` is the one setting libinput has no part in: Skarn multiplies what the device
//! scrolls by it ([`scaled_scroll`]).
//!
//! Touchscreens and drawing tablets move no pointer of their own: they say where on themselves
//! a finger or a pen is. `[input.touchscreen]` and `[input.tablet]` say which output that is
//! ([`mapped_output`]) and the little libinput has for them ([`absolute_settings`]); a device's
//! own table says it for that device.

use serde::{de, Deserialize, Deserializer, Serialize};
use smithay::reexports::input::{
    ClickMethod as LibinputClick, Device as InputDevice, DeviceCapability, DeviceConfigResult, DragLockState,
    ScrollMethod as LibinputScroll, SendEventsMode, TapButtonMap as LibinputTapMap,
};
use tracing::{debug, warn};

use super::{InputConfig, PointerAccel};

/// The range `scroll_factor` is kept in; outside it scrolling is either stuck or useless.
pub const SCROLL_FACTOR_RANGE: (f64, f64) = (0.05, 20.0);

/// A number of the file within `range`, or an error that names its key: the error itself only
/// carries the value's line and column. A `nan` is outside every range.
fn within<E: de::Error>(value: f64, key: &str, range: (f64, f64)) -> Result<f64, E> {
    if (range.0..=range.1).contains(&value) {
        Ok(value)
    } else {
        Err(E::custom(format!("{key} {value} is outside {} ..= {}", range.0, range.1)))
    }
}

/// `scroll_factor`, which is an error outside [`SCROLL_FACTOR_RANGE`].
pub(super) fn checked_factor<'de, D: Deserializer<'de>>(deserializer: D) -> Result<f64, D::Error> {
    within(f64::deserialize(deserializer)?, "scroll_factor", SCROLL_FACTOR_RANGE)
}

fn checked_factor_or_unset<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<f64>, D::Error> {
    Option::<f64>::deserialize(deserializer)?
        .map(|value| within(value, "scroll_factor", SCROLL_FACTOR_RANGE))
        .transpose()
}

/// `accel_speed` of the tables here, which is an error outside -1 ... 1. (`[input] accel_speed`
/// is older than they are and brings a number outside it back instead, which it keeps doing.)
/// `[input.touchpad] swipe_distance`, which is an error outside its range.
fn checked_swipe_distance<'de, D: Deserializer<'de>>(deserializer: D) -> Result<f64, D::Error> {
    within(f64::deserialize(deserializer)?, "swipe_distance", crate::gestures::SWIPE_DISTANCE_RANGE)
}

fn checked_speed<'de, D: Deserializer<'de>>(deserializer: D) -> Result<f64, D::Error> {
    within(f64::deserialize(deserializer)?, "accel_speed", (-1.0, 1.0))
}

fn checked_speed_or_unset<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<f64>, D::Error> {
    Option::<f64>::deserialize(deserializer)?
        .map(|value| within(value, "accel_speed", (-1.0, 1.0)))
        .transpose()
}

/// How a device scrolls (`scroll_method`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ScrollMethod {
    /// Two fingers moved together (touchpads).
    TwoFinger,
    /// One finger along the right or the bottom edge (touchpads).
    Edge,
    /// Moving the device while a button is held: a trackpoint's middle button, a trackball.
    OnButtonDown,
    /// Only a wheel scrolls.
    #[serde(rename = "none", alias = "off")]
    Off,
}

impl ScrollMethod {
    fn libinput(self) -> LibinputScroll {
        match self {
            ScrollMethod::TwoFinger => LibinputScroll::TwoFinger,
            ScrollMethod::Edge => LibinputScroll::Edge,
            ScrollMethod::OnButtonDown => LibinputScroll::OnButtonDown,
            ScrollMethod::Off => LibinputScroll::NoScroll,
        }
    }
}

/// What a press of a touchpad without separate buttons means (`click_method`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ClickMethod {
    /// Where the finger is decides: the bottom right corner is the right button.
    ButtonAreas,
    /// How many fingers are down decides: two is the right button, three the middle one.
    Clickfinger,
}

impl ClickMethod {
    fn libinput(self) -> LibinputClick {
        match self {
            ClickMethod::ButtonAreas => LibinputClick::ButtonAreas,
            ClickMethod::Clickfinger => LibinputClick::Clickfinger,
        }
    }
}

/// Which button a tap with two and with three fingers is (`tap_button_map`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum TapButtonMap {
    /// One, two, three fingers: left, right, middle.
    #[default]
    Lrm,
    /// One, two, three fingers: left, middle, right.
    Lmr,
}

impl TapButtonMap {
    fn libinput(self) -> LibinputTapMap {
        match self {
            TapButtonMap::Lrm => LibinputTapMap::LeftRightMiddle,
            TapButtonMap::Lmr => LibinputTapMap::LeftMiddleRight,
        }
    }
}

/// Whether a device is listened to (`events`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum DeviceEvents {
    #[default]
    Enabled,
    /// The device is ignored altogether.
    Disabled,
    /// Ignored while a mouse is plugged in: a laptop's touchpad.
    DisabledOnExternalMouse,
}

impl DeviceEvents {
    fn libinput(self) -> SendEventsMode {
        match self {
            DeviceEvents::Enabled => SendEventsMode::ENABLED,
            DeviceEvents::Disabled => SendEventsMode::DISABLED,
            DeviceEvents::DisabledOnExternalMouse => SendEventsMode::DISABLED_ON_EXTERNAL_MOUSE,
        }
    }
}

/// `[input.touchpad]`: what touchpads get in place of `[input]`'s pointer settings.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct TouchpadConfig {
    /// Whether touchpads are listened to.
    pub events: DeviceEvents,
    /// Acceleration profile; adaptive, as every touchpad is made to be used.
    pub accel_profile: PointerAccel,
    /// Speed, -1 … 1.
    #[serde(deserialize_with = "checked_speed")]
    pub accel_speed: f64,
    /// A tap is a click.
    pub tap: bool,
    /// A tap and then a touch that stays down drags.
    pub tap_drag: bool,
    /// A drag begun that way goes on after the finger lifts, until another tap.
    pub drag_lock: bool,
    /// The buttons of two and three finger taps.
    pub tap_button_map: TapButtonMap,
    /// The content follows the fingers, as on a phone.
    pub natural_scroll: bool,
    /// The touchpad is ignored while keys are being typed.
    pub disable_while_typing: bool,
    /// How it scrolls; unset: the device's own way, two fingers on anything recent.
    pub scroll_method: Option<ScrollMethod>,
    /// What a press means; unset: the device's own way.
    pub click_method: Option<ClickMethod>,
    /// Left and right pressed together are the middle button; unset: the device's default.
    pub middle_emulation: Option<bool>,
    /// The buttons swapped.
    pub left_handed: bool,
    /// What it scrolls is multiplied by this.
    #[serde(deserialize_with = "checked_factor")]
    pub scroll_factor: f64,
    /// How far three or four fingers travel, in libinput's units of pointer motion, before a
    /// swipe bound in `[binds]` runs its action ([`crate::gestures`]).
    #[serde(deserialize_with = "checked_swipe_distance")]
    pub swipe_distance: f64,
}

impl Default for TouchpadConfig {
    fn default() -> Self {
        TouchpadConfig {
            events: DeviceEvents::Enabled,
            accel_profile: PointerAccel::Adaptive,
            accel_speed: 0.0,
            tap: true,
            tap_drag: true,
            drag_lock: false,
            tap_button_map: TapButtonMap::Lrm,
            natural_scroll: false,
            disable_while_typing: true,
            scroll_method: None,
            click_method: None,
            middle_emulation: None,
            left_handed: false,
            scroll_factor: 1.0,
            swipe_distance: 120.0,
        }
    }
}

/// `[input.devices."<name>"]`: one device's own settings. Every key is optional; one left out
/// is what `[input]` or `[input.touchpad]` says. The touchpad keys do nothing on a device that
/// is not one, and `output` only on a touchscreen or a tablet.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct DeviceConfig {
    pub events: Option<DeviceEvents>,
    pub accel_profile: Option<PointerAccel>,
    #[serde(deserialize_with = "checked_speed_or_unset")]
    pub accel_speed: Option<f64>,
    pub natural_scroll: Option<bool>,
    pub left_handed: Option<bool>,
    pub middle_emulation: Option<bool>,
    pub scroll_method: Option<ScrollMethod>,
    #[serde(deserialize_with = "checked_factor_or_unset")]
    pub scroll_factor: Option<f64>,
    pub tap: Option<bool>,
    pub tap_drag: Option<bool>,
    pub drag_lock: Option<bool>,
    pub tap_button_map: Option<TapButtonMap>,
    pub disable_while_typing: Option<bool>,
    pub click_method: Option<ClickMethod>,
    /// The output a touchscreen or a tablet is laid over ([`mapped_output`]).
    pub output: Option<String>,
}

/// `[input.touchscreen]`: every touchscreen's settings.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct TouchscreenConfig {
    /// Whether touchscreens are listened to.
    pub enabled: bool,
    /// The output touches land on; unset: the built-in panel, else the first output.
    pub output: Option<String>,
}

impl Default for TouchscreenConfig {
    fn default() -> Self {
        TouchscreenConfig {
            enabled: true,
            output: None,
        }
    }
}

/// `[input.tablet]`: every drawing tablet's settings.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct TabletConfig {
    /// The output the tablet's surface is laid over; unset: the first output.
    pub output: Option<String>,
    /// The tablet turned half round, its buttons on the other side.
    pub left_handed: bool,
}

/// A device that says where on itself something is, and so is laid over an output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AbsoluteKind {
    Touchscreen,
    Tablet,
}

/// What libinput is told about a touchscreen or a tablet: whether it is listened to, and for a
/// tablet which way round it lies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AbsoluteSettings {
    pub events: DeviceEvents,
    pub left_handed: bool,
}

/// The settings of the touchscreen or tablet called `name`: its kind's table, then its own.
pub fn absolute_settings(input: &InputConfig, name: &str, kind: AbsoluteKind) -> AbsoluteSettings {
    let (events, left_handed) = match kind {
        AbsoluteKind::Touchscreen if input.touchscreen.enabled => (DeviceEvents::Enabled, false),
        AbsoluteKind::Touchscreen => (DeviceEvents::Disabled, false),
        AbsoluteKind::Tablet => (DeviceEvents::Enabled, input.tablet.left_handed),
    };
    let own = input.devices.get(name);
    AbsoluteSettings {
        events: own.and_then(|own| own.events).unwrap_or(events),
        left_handed: own.and_then(|own| own.left_handed).unwrap_or(left_handed),
    }
}

/// Whether `device` is a drawing tablet or a touchscreen, and which.
pub fn absolute_kind(device: &InputDevice) -> Option<AbsoluteKind> {
    if device.has_capability(DeviceCapability::TabletTool) {
        Some(AbsoluteKind::Tablet)
    } else if device.has_capability(DeviceCapability::Touch) {
        Some(AbsoluteKind::Touchscreen)
    } else {
        None
    }
}

/// Hands `settings` to a touchscreen or a tablet.
pub fn apply_absolute_settings(device: &mut InputDevice, settings: AbsoluteSettings) {
    let name = device.name().into_owned();
    // A touchscreen has no "while a mouse is plugged in".
    let mode = match settings.events.libinput() {
        mode if device.config_send_events_modes().contains(mode) => mode,
        _ => SendEventsMode::ENABLED,
    };
    if let Err(err) = device.config_send_events_set_mode(mode) {
        warn!(device = %name, "cannot set whether the device is listened to: {err:?}");
    }
    if device.config_left_handed_is_available() {
        if let Err(err) = device.config_left_handed_set(settings.left_handed) {
            warn!(device = %name, "cannot turn the tablet round: {err:?}");
        }
    }
}

/// Which of `outputs` (their connector names, the first one first) the touchscreen or tablet
/// called `name` is laid over: the one its own table names, else the one its kind's table
/// names, else for a touchscreen the built-in panel it is most likely glued to, else the first.
/// A name that is no output's (unplugged, mistyped) is passed over. `None` without outputs.
pub fn mapped_output<'a>(input: &InputConfig, name: &str, kind: AbsoluteKind, outputs: &[&'a str]) -> Option<&'a str> {
    let present = |wanted: Option<&String>| {
        wanted.and_then(|wanted| outputs.iter().copied().find(|output| *output == wanted.as_str()))
    };
    let of_kind = match kind {
        AbsoluteKind::Touchscreen => input.touchscreen.output.as_ref(),
        AbsoluteKind::Tablet => input.tablet.output.as_ref(),
    };
    present(input.devices.get(name).and_then(|own| own.output.as_ref()))
        .or_else(|| present(of_kind))
        .or_else(|| {
            (kind == AbsoluteKind::Touchscreen)
                .then(|| outputs.iter().copied().find(|output| is_built_in(output)))
                .flatten()
        })
        .or_else(|| outputs.first().copied())
}

/// Whether the connector called `output` is a laptop's or a tablet's own panel.
pub fn is_built_in(output: &str) -> bool {
    ["eDP-", "LVDS-", "DSI-"].iter().any(|prefix| output.starts_with(prefix))
}

/// What a touchpad is told on top of what every pointing device is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TouchpadSettings {
    pub tap: bool,
    pub tap_drag: bool,
    pub drag_lock: bool,
    pub tap_button_map: TapButtonMap,
    pub disable_while_typing: bool,
    /// `None`: the device's default.
    pub click_method: Option<ClickMethod>,
}

/// Everything one device is told ([`device_settings`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DeviceSettings {
    pub events: DeviceEvents,
    pub accel_profile: PointerAccel,
    /// Within -1 … 1.
    pub accel_speed: f64,
    pub natural_scroll: bool,
    pub left_handed: bool,
    /// `None`: the device's default.
    pub middle_emulation: Option<bool>,
    /// `None`: the device's default.
    pub scroll_method: Option<ScrollMethod>,
    /// Within [`SCROLL_FACTOR_RANGE`].
    pub scroll_factor: f64,
    /// Only for a touchpad.
    pub touchpad: Option<TouchpadSettings>,
}

/// A speed libinput accepts: within -1 … 1, and 0 for what is no number (a `nan` in the file).
pub fn speed(value: f64) -> f64 {
    if value.is_finite() {
        value.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

/// A scroll factor within [`SCROLL_FACTOR_RANGE`], and 1 for what is no number.
pub fn scroll_factor(value: f64) -> f64 {
    if value.is_finite() {
        value.clamp(SCROLL_FACTOR_RANGE.0, SCROLL_FACTOR_RANGE.1)
    } else {
        1.0
    }
}

/// The settings of the device called `name`, a touchpad or not, under `input`: `[input]` or
/// `[input.touchpad]`, and over it the device's own table.
pub fn device_settings(input: &InputConfig, name: &str, touchpad: bool) -> DeviceSettings {
    let pad = &input.touchpad;
    let mut settings = if touchpad {
        DeviceSettings {
            events: pad.events,
            accel_profile: pad.accel_profile,
            accel_speed: pad.accel_speed,
            natural_scroll: pad.natural_scroll,
            left_handed: pad.left_handed,
            middle_emulation: pad.middle_emulation,
            scroll_method: pad.scroll_method,
            scroll_factor: pad.scroll_factor,
            touchpad: Some(TouchpadSettings {
                tap: pad.tap,
                tap_drag: pad.tap_drag,
                drag_lock: pad.drag_lock,
                tap_button_map: pad.tap_button_map,
                disable_while_typing: pad.disable_while_typing,
                click_method: pad.click_method,
            }),
        }
    } else {
        DeviceSettings {
            events: DeviceEvents::Enabled,
            accel_profile: input.accel_profile,
            accel_speed: input.accel_speed,
            natural_scroll: input.natural_scroll,
            left_handed: input.left_handed,
            middle_emulation: input.middle_emulation,
            scroll_method: input.scroll_method,
            scroll_factor: input.scroll_factor,
            touchpad: None,
        }
    };
    if let Some(own) = input.devices.get(name) {
        settings.events = own.events.unwrap_or(settings.events);
        settings.accel_profile = own.accel_profile.unwrap_or(settings.accel_profile);
        settings.accel_speed = own.accel_speed.unwrap_or(settings.accel_speed);
        settings.natural_scroll = own.natural_scroll.unwrap_or(settings.natural_scroll);
        settings.left_handed = own.left_handed.unwrap_or(settings.left_handed);
        settings.middle_emulation = own.middle_emulation.or(settings.middle_emulation);
        settings.scroll_method = own.scroll_method.or(settings.scroll_method);
        settings.scroll_factor = own.scroll_factor.unwrap_or(settings.scroll_factor);
        if let Some(pad) = &mut settings.touchpad {
            pad.tap = own.tap.unwrap_or(pad.tap);
            pad.tap_drag = own.tap_drag.unwrap_or(pad.tap_drag);
            pad.drag_lock = own.drag_lock.unwrap_or(pad.drag_lock);
            pad.tap_button_map = own.tap_button_map.unwrap_or(pad.tap_button_map);
            pad.disable_while_typing = own.disable_while_typing.unwrap_or(pad.disable_while_typing);
            pad.click_method = own.click_method.or(pad.click_method);
        }
    }
    settings.accel_speed = speed(settings.accel_speed);
    settings.scroll_factor = scroll_factor(settings.scroll_factor);
    settings
}

/// Whether libinput can tap on `device`, which is what makes it a touchpad.
pub fn is_touchpad(device: &InputDevice) -> bool {
    device.config_tap_finger_count() > 0
}

/// Hands `settings` to `device`, each one only where the device has it.
pub fn apply_device_settings(device: &mut InputDevice, settings: &DeviceSettings) {
    let name = device.name().into_owned();
    let report = |what: &str, result: DeviceConfigResult| {
        if let Err(err) = result {
            warn!(device = %name, "cannot set {what}: {err:?}");
        }
    };

    let mode = settings.events.libinput();
    if mode == SendEventsMode::ENABLED || device.config_send_events_modes().contains(mode) {
        report("whether the device is listened to", device.config_send_events_set_mode(mode));
    } else {
        debug!(device = %name, events = ?settings.events, "the device cannot be switched off that way");
    }

    if device.config_accel_is_available() {
        let profile = settings.accel_profile.profile();
        if device.config_accel_profiles().contains(&profile) {
            report("the acceleration profile", device.config_accel_set_profile(profile));
        } else {
            debug!(
                device = %name,
                profile = settings.accel_profile.as_str(),
                "the device has no such acceleration profile"
            );
        }
        report("the pointer speed", device.config_accel_set_speed(settings.accel_speed));
    }

    if device.config_scroll_has_natural_scroll() {
        report(
            "natural scrolling",
            device.config_scroll_set_natural_scroll_enabled(settings.natural_scroll),
        );
    }
    if device.config_left_handed_is_available() {
        report("left-handed buttons", device.config_left_handed_set(settings.left_handed));
    }
    if device.config_middle_emulation_is_available() {
        let on = settings
            .middle_emulation
            .unwrap_or_else(|| device.config_middle_emulation_default_enabled());
        report("middle button emulation", device.config_middle_emulation_set_enabled(on));
    }

    let methods = device.config_scroll_methods();
    let method = match settings.scroll_method {
        Some(method) => Some(method.libinput()),
        None => device.config_scroll_default_method(),
    };
    match method {
        // `NoScroll` is every device's to choose, and in no list.
        Some(method) if method == LibinputScroll::NoScroll || methods.contains(&method) => {
            if !methods.is_empty() {
                report("the scroll method", device.config_scroll_set_method(method));
            }
        }
        Some(method) => debug!(device = %name, ?method, "the device cannot scroll that way"),
        None => {}
    }

    let Some(pad) = settings.touchpad else {
        return;
    };
    report("tapping", device.config_tap_set_enabled(pad.tap));
    report("dragging by tap", device.config_tap_set_drag_enabled(pad.tap_drag));
    let lock = if pad.drag_lock {
        DragLockState::EnabledTimeout
    } else {
        DragLockState::Disabled
    };
    report("the drag lock", device.config_tap_set_drag_lock_enabled(lock));
    report(
        "the buttons of taps",
        device.config_tap_set_button_map(pad.tap_button_map.libinput()),
    );
    if device.config_dwt_is_available() {
        report(
            "switching off while typing",
            device.config_dwt_set_enabled(pad.disable_while_typing),
        );
    }
    let methods = device.config_click_methods();
    let method = match pad.click_method {
        Some(method) => Some(method.libinput()),
        None => device.config_click_default_method(),
    };
    match method {
        Some(method) if methods.contains(&method) => {
            report("the click method", device.config_click_set_method(method));
        }
        Some(method) => debug!(device = %name, ?method, "the device cannot click that way"),
        None => {}
    }
}

/// A scroll of `amount` (and, from a wheel, `v120` 120ths of a notch) by a device whose
/// `scroll_factor` is `factor`. The steps are rounded away from nothing, so that a wheel slowed
/// to a tenth still moves something with every notch.
pub fn scaled_scroll(amount: f64, v120: Option<f64>, factor: f64) -> (f64, Option<f64>) {
    if factor == 1.0 {
        return (amount, v120);
    }
    let steps = v120.map(|steps| {
        let scaled = steps * factor;
        if scaled == 0.0 {
            0.0
        } else if scaled.abs() < 1.0 {
            scaled.signum()
        } else {
            scaled.round()
        }
    });
    (amount * factor, steps)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn input(toml: &str) -> InputConfig {
        crate::config::parse(toml).unwrap().input
    }

    #[test]
    fn a_touchscreen_or_tablet_is_laid_over_the_output_its_tables_name() {
        use AbsoluteKind::{Tablet, Touchscreen};
        let outputs = ["DP-1", "eDP-1", "HDMI-A-1"];
        // Nothing said: a touchscreen is the built-in panel's, a tablet the first output's.
        let config = InputConfig::default();
        assert_eq!(mapped_output(&config, "Screen", Touchscreen, &outputs), Some("eDP-1"));
        assert_eq!(mapped_output(&config, "Pen", Tablet, &outputs), Some("DP-1"));
        // A desktop's touch monitor: no built-in panel, the first.
        assert_eq!(mapped_output(&config, "Screen", Touchscreen, &["DP-1", "DP-2"]), Some("DP-1"));
        assert_eq!(mapped_output(&config, "Screen", Touchscreen, &[]), None);

        // The kind's table, and over it the device's own.
        let config = input(
            r#"
            [input.touchscreen]
            output = "HDMI-A-1"
            [input.tablet]
            output = "eDP-1"
            [input.devices."Second Pen"]
            output = "HDMI-A-1"
            "#,
        );
        assert_eq!(mapped_output(&config, "Screen", Touchscreen, &outputs), Some("HDMI-A-1"));
        assert_eq!(mapped_output(&config, "Pen", Tablet, &outputs), Some("eDP-1"));
        assert_eq!(mapped_output(&config, "Second Pen", Tablet, &outputs), Some("HDMI-A-1"));
        // An output that is not there (unplugged) is passed over, down to the default.
        assert_eq!(mapped_output(&config, "Second Pen", Tablet, &["DP-1", "eDP-1"]), Some("eDP-1"));
        assert_eq!(mapped_output(&config, "Second Pen", Tablet, &["DP-1", "DP-2"]), Some("DP-1"));
        assert_eq!(mapped_output(&config, "Screen", Touchscreen, &["DP-1", "eDP-1"]), Some("eDP-1"));

        assert!(is_built_in("eDP-1") && is_built_in("LVDS-1") && is_built_in("DSI-1"));
        assert!(!is_built_in("DP-1") && !is_built_in("HDMI-A-1"));
    }

    #[test]
    fn what_libinput_is_told_about_touchscreens_and_tablets() {
        use AbsoluteKind::{Tablet, Touchscreen};
        let config = InputConfig::default();
        let on = AbsoluteSettings {
            events: DeviceEvents::Enabled,
            left_handed: false,
        };
        assert_eq!(absolute_settings(&config, "Screen", Touchscreen), on);
        assert_eq!(absolute_settings(&config, "Pen", Tablet), on);

        let config = input(
            r#"
            [input.touchscreen]
            enabled = false
            [input.tablet]
            left_handed = true
            [input.devices."Kiosk Screen"]
            events = "enabled"
            [input.devices."Right Pen"]
            left_handed = false
            "#,
        );
        assert_eq!(absolute_settings(&config, "Screen", Touchscreen).events, DeviceEvents::Disabled);
        assert_eq!(absolute_settings(&config, "Kiosk Screen", Touchscreen).events, DeviceEvents::Enabled);
        assert!(absolute_settings(&config, "Pen", Tablet).left_handed);
        assert!(!absolute_settings(&config, "Right Pen", Tablet).left_handed);
        // A touchscreen is not turned round by the tablets' setting.
        assert!(!absolute_settings(&config, "Screen", Touchscreen).left_handed);
    }

    #[test]
    fn mice_and_touchpads_start_from_their_own_tables() {
        let config = InputConfig::default();
        let mouse = device_settings(&config, "Logitech G309", false);
        assert_eq!(mouse.accel_profile, PointerAccel::Flat);
        assert_eq!(mouse.accel_speed, 0.0);
        assert!(!mouse.natural_scroll && !mouse.left_handed);
        assert_eq!((mouse.middle_emulation, mouse.scroll_method), (None, None));
        assert_eq!(mouse.scroll_factor, 1.0);
        assert_eq!(mouse.events, DeviceEvents::Enabled);
        assert_eq!(mouse.touchpad, None, "a mouse is told nothing about tapping");

        let pad = device_settings(&config, "SynPS/2 Synaptics TouchPad", true);
        assert_eq!(pad.accel_profile, PointerAccel::Adaptive);
        let touch = pad.touchpad.expect("a touchpad's settings");
        assert!(touch.tap && touch.tap_drag && !touch.drag_lock && touch.disable_while_typing);
        assert_eq!(touch.tap_button_map, TapButtonMap::Lrm);
        assert_eq!(touch.click_method, None);
        assert!(!pad.natural_scroll);
    }

    #[test]
    fn the_file_sets_each_table_and_one_does_not_reach_the_other() {
        let config = input(
            "[input]\naccel_speed = 0.5\nnatural_scroll = true\nleft_handed = true\n\
             middle_emulation = true\nscroll_method = \"on-button-down\"\nscroll_factor = 2.0\n\
             [input.touchpad]\ntap = false\nnatural_scroll = false\naccel_speed = -0.25\n\
             click_method = \"clickfinger\"\ntap_button_map = \"lmr\"\ndrag_lock = true\n\
             disable_while_typing = false\nscroll_method = \"edge\"\nscroll_factor = 0.5\n\
             events = \"disabled-on-external-mouse\"\n",
        );
        let mouse = device_settings(&config, "m", false);
        assert_eq!(mouse.accel_speed, 0.5);
        assert!(mouse.natural_scroll && mouse.left_handed);
        assert_eq!(mouse.middle_emulation, Some(true));
        assert_eq!(mouse.scroll_method, Some(ScrollMethod::OnButtonDown));
        assert_eq!(mouse.scroll_factor, 2.0);
        assert_eq!(mouse.events, DeviceEvents::Enabled);

        let pad = device_settings(&config, "t", true);
        assert_eq!(pad.accel_speed, -0.25);
        assert!(!pad.natural_scroll && !pad.left_handed);
        assert_eq!(pad.middle_emulation, None);
        assert_eq!(pad.scroll_method, Some(ScrollMethod::Edge));
        assert_eq!(pad.scroll_factor, 0.5);
        assert_eq!(pad.events, DeviceEvents::DisabledOnExternalMouse);
        let touch = pad.touchpad.unwrap();
        assert!(!touch.tap && touch.drag_lock && !touch.disable_while_typing);
        assert_eq!(touch.tap_button_map, TapButtonMap::Lmr);
        assert_eq!(touch.click_method, Some(ClickMethod::Clickfinger));
    }

    #[test]
    fn a_devices_own_table_wins_key_by_key() {
        let config = input(
            "[input]\naccel_speed = 0.5\n[input.touchpad]\ntap = true\n\
             [input.devices.\"Logitech G309\"]\naccel_speed = -0.3\naccel_profile = \"adaptive\"\n\
             scroll_factor = 3.0\ntap = false\n\
             [input.devices.\"Pad\"]\ntap = false\nnatural_scroll = true\nevents = \"disabled\"\n\
             click_method = \"button-areas\"\n",
        );
        let own = device_settings(&config, "Logitech G309", false);
        assert_eq!((own.accel_profile, own.accel_speed), (PointerAccel::Adaptive, -0.3));
        assert_eq!(own.scroll_factor, 3.0);
        assert_eq!(own.touchpad, None, "tap on a mouse is nothing");
        // Another mouse keeps `[input]`.
        let other = device_settings(&config, "Logitech G502", false);
        assert_eq!((other.accel_profile, other.accel_speed), (PointerAccel::Flat, 0.5));
        assert_eq!(other.scroll_factor, 1.0);
        // Names are exact.
        assert_eq!(device_settings(&config, "logitech g309", false), other);

        let pad = device_settings(&config, "Pad", true);
        assert_eq!(pad.events, DeviceEvents::Disabled);
        assert!(pad.natural_scroll);
        let touch = pad.touchpad.unwrap();
        assert!(!touch.tap);
        assert!(touch.tap_drag, "what the table leaves out is the touchpads'");
        assert_eq!(touch.click_method, Some(ClickMethod::ButtonAreas));
    }

    #[test]
    fn numbers_out_of_range_and_wrong_words_are_errors() {
        // The one number older than this file is brought back, as it always was.
        let config = input("[input]\naccel_speed = 9.0\n");
        assert_eq!(device_settings(&config, "m", false).accel_speed, 1.0);
        assert_eq!(speed(f64::NAN), 0.0);
        assert_eq!(scroll_factor(f64::INFINITY), 1.0);
        assert_eq!(scroll_factor(0.0), SCROLL_FACTOR_RANGE.0);

        for (wrong, says) in [
            ("[input]\nscroll_factor = 0.0\n", "scroll_factor 0 is outside 0.05 ..= 20"),
            ("[input.touchpad]\nscroll_factor = inf\n", "scroll_factor inf is outside"),
            ("[input.touchpad]\naccel_speed = nan\n", "accel_speed NaN is outside -1 ..= 1"),
            ("[input.devices.x]\nscroll_factor = 1000.0\n", "scroll_factor 1000 is outside"),
            ("[input.devices.x]\naccel_speed = -7.0\n", "accel_speed -7 is outside -1 ..= 1"),
        ] {
            let error = crate::config::parse(wrong).unwrap_err();
            assert!(error.contains(says), "{wrong}: {error}");
        }
        for wrong in [
            "[input]\nscroll_method = \"three-finger\"\n",
            "[input.touchpad]\nclick_method = \"tap\"\n",
            "[input.touchpad]\ntap_button_map = \"rlm\"\n",
            "[input.touchpad]\nevents = \"sometimes\"\n",
            "[input.touchpad]\ntaps = true\n",
            "[input.devices.x]\nspeed = 1.0\n",
            "[input.devices.x]\ntap = \"yes\"\n",
        ] {
            assert!(crate::config::parse(wrong).is_err(), "{wrong}");
        }
        assert_eq!(
            input("[input]\nscroll_method = \"off\"\n").scroll_method,
            Some(ScrollMethod::Off),
            "\"off\" is \"none\""
        );
    }

    #[test]
    fn the_tables_read_back_as_they_are_written() {
        let config = input(
            "[input.touchpad]\nscroll_method = \"two-finger\"\nclick_method = \"clickfinger\"\n\
             events = \"disabled-on-external-mouse\"\ntap_button_map = \"lmr\"\n\
             [input.devices.a]\nscroll_method = \"none\"\n",
        );
        let json = serde_json::to_value(&config).unwrap();
        assert_eq!(json["touchpad"]["scroll_method"], "two-finger");
        assert_eq!(json["touchpad"]["click_method"], "clickfinger");
        assert_eq!(json["touchpad"]["events"], "disabled-on-external-mouse");
        assert_eq!(json["touchpad"]["tap_button_map"], "lmr");
        assert_eq!(json["devices"]["a"]["scroll_method"], "none");
        assert_eq!(config.devices, BTreeMap::from([(
            "a".to_string(),
            DeviceConfig {
                scroll_method: Some(ScrollMethod::Off),
                ..DeviceConfig::default()
            }
        )]));
    }

    #[test]
    fn a_scroll_is_multiplied_and_a_slowed_wheel_still_steps() {
        assert_eq!(scaled_scroll(15.0, Some(120.0), 1.0), (15.0, Some(120.0)));
        assert_eq!(scaled_scroll(15.0, Some(120.0), 2.0), (30.0, Some(240.0)));
        assert_eq!(scaled_scroll(-15.0, Some(-120.0), 0.5), (-7.5, Some(-60.0)));
        // A touchpad has no steps.
        assert_eq!(scaled_scroll(3.0, None, 0.5), (1.5, None));
        // A high-resolution wheel's smallest step, slowed: still a step, in its direction.
        assert_eq!(scaled_scroll(0.5, Some(4.0), 0.05).1, Some(1.0));
        assert_eq!(scaled_scroll(-0.5, Some(-4.0), 0.05).1, Some(-1.0));
        assert_eq!(scaled_scroll(0.0, Some(0.0), 0.05), (0.0, Some(0.0)));
    }
}
