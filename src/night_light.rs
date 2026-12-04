//! The night light: after dark, the white of every output moves to a warmer colour temperature
//! (`[night_light]`).
//!
//! *When* is decided here. [`scheduled`] says how far into the night the clock is: 0 by day, 1 at
//! night, in between while one becomes the other; from fixed times, or from sunset and sunrise at
//! a place ([`sun`]). The `night-light` action overrides it, until the schedule says the same
//! again, so a night light switched off in the evening is back the next one.
//!
//! *How* is the output's. The temperature becomes a gain for each channel
//! ([`crate::color::math::white_gains`]) in the output's final display resolve, next to its
//! brightness ([`crate::backend::hdr::Presentation`]). That step comes after everything that can
//! be captured, so no screenshot, screencast or copy of a window is ever tinted. And real HDR
//! content stays exact: unless `hdr = true`, an output has no night light for as long as it
//! shows such content.

use std::time::{Duration, Instant};

use chrono::{Datelike, Offset, Timelike};
use serde::{de, Deserialize, Deserializer, Serialize, Serializer};
use skarn_ipc::{action::Toggle, ActionReply, ErrorBody};
use smithay::reexports::calloop::{
    timer::{TimeoutAction, Timer},
    RegistrationToken,
};
use tracing::{debug, info};

use crate::{
    backend::hdr::Night,
    color::math::{MIN_KELVIN, NEUTRAL_KELVIN},
    config::Config,
    state::Skarn,
};

/// How long a change that is not the schedule's own (the action, a new config) takes to show.
const FADE: Duration = Duration::from_millis(1500);
/// Between two steps of that change.
const FADE_STEP: Duration = Duration::from_millis(33);
/// Between two steps of the schedule's change from day to night and back: a few kelvin each.
const RAMP_STEP: Duration = Duration::from_secs(5);
/// Between two looks at the clock otherwise. Short enough that a changed clock, a new time zone
/// or a night spent suspended shows within a minute.
const WATCH: Duration = Duration::from_secs(60);

const DAY: f64 = 24.0 * 60.0;

// ---- the config ---------------------------------------------------------------------------------

/// `[night_light]`.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct NightLightConfig {
    /// Follow `schedule`. false: only the `night-light` action turns the night light on.
    pub enabled: bool,
    /// The colour temperature at night, 1700 ..= 6500 K (6500: no change).
    #[serde(deserialize_with = "checked::temperature")]
    pub temperature: u32,
    /// When it is night.
    pub schedule: Schedule,
    /// `schedule = "times"`: when the night begins, `"HH:MM"` local time.
    pub from: ClockTime,
    /// `schedule = "times"`: when it ends.
    pub until: ClockTime,
    /// `schedule = "sun"`: where. −90 ..= 90; with `longitude` or not at all.
    #[serde(deserialize_with = "checked::latitude", skip_serializing_if = "Option::is_none")]
    pub latitude: Option<f64>,
    /// −180 ..= 180, east positive; with `latitude` or not at all.
    #[serde(deserialize_with = "checked::longitude", skip_serializing_if = "Option::is_none")]
    pub longitude: Option<f64>,
    /// How long day takes to become night, and night day: 0 ..= 180 minutes.
    #[serde(deserialize_with = "checked::transition")]
    pub transition_minutes: u32,
    /// Warm real HDR content too. false: an output showing such content shows it exact, without
    /// the night light, for as long as it is on screen.
    pub hdr: bool,
}

impl Default for NightLightConfig {
    fn default() -> Self {
        NightLightConfig {
            enabled: false,
            temperature: 4000,
            schedule: Schedule::Times,
            from: ClockTime(20 * 60),
            until: ClockTime(7 * 60),
            latitude: None,
            longitude: None,
            transition_minutes: 30,
            hdr: false,
        }
    }
}

/// `[night_light] schedule`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Schedule {
    /// From `from` until `until`.
    #[default]
    Times,
    /// From sunset until sunrise at `latitude`, `longitude`.
    Sun,
    /// All day.
    Always,
}

impl Schedule {
    pub fn as_str(self) -> &'static str {
        match self {
            Schedule::Times => "times",
            Schedule::Sun => "sun",
            Schedule::Always => "always",
        }
    }
}

/// A time of the day, written `"HH:MM"`: minutes after midnight.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClockTime(pub u16);

impl ClockTime {
    pub fn parse(text: &str) -> Option<ClockTime> {
        let (hours, minutes) = text.split_once(':')?;
        let digits = |part: &str, most: usize| (1..=most).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_digit());
        if !digits(hours, 2) || !digits(minutes, 2) || minutes.len() != 2 {
            return None;
        }
        let (hours, minutes): (u16, u16) = (hours.parse().ok()?, minutes.parse().ok()?);
        (hours < 24 && minutes < 60).then_some(ClockTime(hours * 60 + minutes))
    }
}

impl std::fmt::Display for ClockTime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:02}:{:02}", self.0 / 60, self.0 % 60)
    }
}

impl Serialize for ClockTime {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for ClockTime {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        ClockTime::parse(&text)
            .ok_or_else(|| de::Error::custom(format!("{text:?} is not a time of the day (\"HH:MM\", 00:00 ... 23:59)")))
    }
}

mod checked {
    use serde::{de::Error, Deserialize, Deserializer};

    use crate::color::math::{MIN_KELVIN, NEUTRAL_KELVIN};

    pub fn temperature<'de, D: Deserializer<'de>>(de: D) -> Result<u32, D::Error> {
        let value = u32::deserialize(de)?;
        if !(MIN_KELVIN as u32..=NEUTRAL_KELVIN as u32).contains(&value) {
            return Err(D::Error::custom(format!(
                "temperature {value} is outside {} ..= {}",
                MIN_KELVIN as u32, NEUTRAL_KELVIN as u32
            )));
        }
        Ok(value)
    }

    pub fn transition<'de, D: Deserializer<'de>>(de: D) -> Result<u32, D::Error> {
        let value = u32::deserialize(de)?;
        if value > 180 {
            return Err(D::Error::custom(format!("transition_minutes {value} is outside 0 ..= 180")));
        }
        Ok(value)
    }

    fn coordinate<'de, D: Deserializer<'de>>(de: D, key: &str, limit: f64) -> Result<Option<f64>, D::Error> {
        let value = f64::deserialize(de)?;
        if !(-limit..=limit).contains(&value) {
            return Err(D::Error::custom(format!("{key} {value} is outside -{limit} ..= {limit}")));
        }
        Ok(Some(value))
    }

    pub fn latitude<'de, D: Deserializer<'de>>(de: D) -> Result<Option<f64>, D::Error> {
        coordinate(de, "latitude", 90.0)
    }

    pub fn longitude<'de, D: Deserializer<'de>>(de: D) -> Result<Option<f64>, D::Error> {
        coordinate(de, "longitude", 180.0)
    }
}

/// The checks between keys, as the `deserialize_with` of the table (the error points at it).
pub fn checked<'de, D: Deserializer<'de>>(deserializer: D) -> Result<NightLightConfig, D::Error> {
    let config = NightLightConfig::deserialize(deserializer)?;
    if config.latitude.is_some() != config.longitude.is_some() {
        return Err(de::Error::custom(
            "[night_light] sets one of latitude and longitude: set both or neither",
        ));
    }
    Ok(config)
}

impl NightLightConfig {
    /// Where `schedule = "sun"` looks at the sky from: this table's coordinates, else the ones
    /// the panel's weather has (`[panel.weather]`).
    pub fn place(&self, config: &Config) -> Option<(f64, f64)> {
        self.latitude.zip(self.longitude).or_else(|| config.panel.weather.coordinates())
    }

    /// For `--check-config`.
    pub fn describe(&self, config: &Config) -> String {
        let when = match self.schedule {
            Schedule::Times => format!("from {} until {}", self.from, self.until),
            Schedule::Always => "always".to_owned(),
            Schedule::Sun => match self.place(config) {
                Some((latitude, longitude)) => format!("sunset to sunrise at {latitude}, {longitude}"),
                None => format!(
                    "sunset to sunrise, but no latitude and longitude are set: from {} until {} instead",
                    self.from, self.until
                ),
            },
        };
        format!(
            "enabled={} temperature={}K {when} transition_minutes={} hdr={}",
            self.enabled, self.temperature, self.transition_minutes, self.hdr
        )
    }
}

// ---- when it is night ---------------------------------------------------------------------------

/// A point in time, as the schedule needs it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Moment {
    /// Minutes since local midnight, with their fraction.
    pub minute: f64,
    /// 1 on the first of January.
    pub day_of_year: u32,
    /// Local time minus UTC, in minutes.
    pub utc_offset: f64,
}

impl Moment {
    pub fn now() -> Moment {
        let now = chrono::Local::now();
        Moment {
            minute: f64::from(now.num_seconds_from_midnight()) / 60.0,
            day_of_year: now.ordinal(),
            utc_offset: f64::from(now.offset().fix().local_minus_utc()) / 60.0,
        }
    }
}

/// How far into a night from `from` until `until` (minutes of the day; a night may pass
/// midnight) `minute` is: 0 outside it, rising to 1 over the first `ramp` minutes and falling
/// back over the last. A night of no length is no night.
pub fn night_strength(minute: f64, from: f64, until: f64, ramp: f64) -> f32 {
    let length = (until - from).rem_euclid(DAY);
    let into = (minute - from).rem_euclid(DAY);
    if into >= length {
        return 0.0;
    }
    if ramp <= 0.0 {
        return 1.0;
    }
    (into / ramp).min((length - into) / ramp).min(1.0) as f32
}

/// The sun over one day at a place.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Sun {
    /// It rises and sets, at these minutes of the UTC day (either may fall outside 0 .. 1440).
    Times { rise: f64, set: f64 },
    /// Midnight sun.
    Up,
    /// Polar night.
    Down,
}

/// Sunrise and sunset on `day_of_year` at `latitude`, `longitude` (degrees, north and east
/// positive), by NOAA's general solar position equations: good to a minute or two away from the
/// poles, which is far more than a ramp of minutes needs.
pub fn sun(day_of_year: u32, latitude: f64, longitude: f64) -> Sun {
    let year = std::f64::consts::TAU / 365.0 * (f64::from(day_of_year) - 1.0);
    // The equation of time in minutes, and the sun's declination in radians.
    let equation = 229.18
        * (0.000075 + 0.001868 * year.cos() - 0.032077 * year.sin() - 0.014615 * (2.0 * year).cos() - 0.040849 * (2.0 * year).sin());
    let declination = 0.006918 - 0.399912 * year.cos() + 0.070257 * year.sin() - 0.006758 * (2.0 * year).cos()
        + 0.000907 * (2.0 * year).sin()
        - 0.002697 * (3.0 * year).cos()
        + 0.00148 * (3.0 * year).sin();
    // The sun's centre 0.833° under the horizon: its upper edge on it, through the air's
    // refraction.
    let latitude = latitude.clamp(-89.9, 89.9).to_radians();
    let cos_hour = 90.833_f64.to_radians().cos() / (latitude.cos() * declination.cos()) - latitude.tan() * declination.tan();
    if cos_hour > 1.0 {
        return Sun::Down;
    }
    if cos_hour < -1.0 {
        return Sun::Up;
    }
    let hour = cos_hour.acos().to_degrees();
    let noon = 720.0 - 4.0 * longitude - equation;
    Sun::Times {
        rise: noon - 4.0 * hour,
        set: noon + 4.0 * hour,
    }
}

/// What the schedule of `config` says at `at`: 0 by day ... 1 at night. `place` is where
/// `schedule = "sun"` looks from ([`NightLightConfig::place`]); without one it goes by the times.
pub fn scheduled(config: &NightLightConfig, place: Option<(f64, f64)>, at: &Moment) -> f32 {
    if !config.enabled {
        return 0.0;
    }
    let ramp = f64::from(config.transition_minutes);
    let times = || night_strength(at.minute, f64::from(config.from.0), f64::from(config.until.0), ramp);
    match (config.schedule, place) {
        (Schedule::Always, _) => 1.0,
        (Schedule::Times, _) | (Schedule::Sun, None) => times(),
        (Schedule::Sun, Some((latitude, longitude))) => match sun(at.day_of_year, latitude, longitude) {
            Sun::Up => 0.0,
            Sun::Down => 1.0,
            Sun::Times { rise, set } => night_strength(at.minute, set + at.utc_offset, rise + at.utc_offset, ramp),
        },
    }
}

/// The colour temperature at `strength` of the way from daylight to `night` kelvin.
pub fn kelvin_at(strength: f32, night: u32) -> f32 {
    let night = (night as f32).clamp(MIN_KELVIN, NEUTRAL_KELVIN);
    NEUTRAL_KELVIN + (night - NEUTRAL_KELVIN) * strength.clamp(0.0, 1.0)
}

/// The `night-light` action's word over the schedule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Forced {
    on: bool,
    /// Whether the schedule has had a night since ("on" only).
    met_night: bool,
}

/// What is left of the action's word once the schedule says `scheduled`. It goes when the
/// schedule has come to say the same: "off" at the next day, "on" at the next full night, or
/// after a night too short to become a full one.
fn settle(forced: Option<Forced>, scheduled: f32) -> Option<Forced> {
    match forced? {
        Forced { on: false, .. } if scheduled <= 0.0 => None,
        Forced { on: true, .. } if scheduled >= 1.0 => None,
        Forced { on: true, met_night: true } if scheduled <= 0.0 => None,
        Forced { on: true, .. } => Some(Forced {
            on: true,
            met_night: scheduled > 0.0,
        }),
        other => Some(other),
    }
}

// ---- the running state --------------------------------------------------------------------------

/// The night light as it runs.
#[derive(Debug, Default)]
pub struct NightLight {
    /// The `night-light` action's word, kept until the schedule agrees with it.
    forced: Option<Forced>,
    /// What is shown: 0 (day) ..= 1 (night).
    shown: f32,
    /// A change under way that is not the schedule's own: what was shown when it began, and when.
    fade: Option<(f32, Instant)>,
    /// Whether anything has been applied yet: the first application shows at once.
    started: bool,
    timer: Option<RegistrationToken>,
    /// A clock for tests.
    #[cfg(test)]
    pub clock: Option<Moment>,
}

impl NightLight {
    /// 0 (day) ..= 1 (night), as shown now.
    pub fn shown(&self) -> f32 {
        self.shown
    }

    fn moment(&self) -> Moment {
        #[cfg(test)]
        if let Some(moment) = self.clock {
            return moment;
        }
        Moment::now()
    }
}

/// Eases a fade's progress in and out.
fn ease(t: f32) -> f32 {
    t * t * (3.0 - 2.0 * t)
}

impl Skarn {
    /// What the night light is to be now, and how long until it must be looked at again: the
    /// schedule, the action's word over it. `None`: nothing will change by itself.
    fn night_light_step(&mut self, now: Instant) -> Option<Duration> {
        let config = &self.config.night_light;
        let scheduled = scheduled(config, config.place(&self.config), &self.night_light.moment());
        let light = &mut self.night_light;
        light.forced = settle(light.forced, scheduled);
        let target = match light.forced {
            Some(forced) => f32::from(u8::from(forced.on)),
            None => scheduled,
        };
        let fading = match light.fade {
            Some((from, since)) if light.started && from != target => {
                let t = now.saturating_duration_since(since).as_secs_f32() / FADE.as_secs_f32();
                if t < 1.0 {
                    light.shown = from + (target - from) * ease(t);
                    true
                } else {
                    false
                }
            }
            _ => false,
        };
        if !fading {
            light.fade = None;
            light.shown = target;
        }
        light.started = true;

        let night = (light.shown > 0.0).then(|| Night {
            kelvin: kelvin_at(light.shown, config.temperature),
            over_hdr: config.hdr,
        });
        self.night_light_show(night);

        let config = &self.config.night_light;
        if fading {
            Some(FADE_STEP)
        } else if self.night_light.forced.is_none() && scheduled > 0.0 && scheduled < 1.0 {
            Some(RAMP_STEP)
        } else {
            // Without a schedule that changes (off, or always on) nothing changes by itself.
            (config.enabled && config.schedule != Schedule::Always).then_some(WATCH)
        }
    }

    /// Gives every output `night`, and draws those it changes.
    fn night_light_show(&mut self, night: Option<Night>) {
        let mut changed = false;
        for device in self.backend.devices.values_mut() {
            for surface in device.surfaces.values_mut() {
                if surface.color.night == night {
                    continue;
                }
                // On or off is another way of drawing the frame (the final resolve appears or
                // goes): start from complete frames.
                if surface.color.night.is_some() != night.is_some() {
                    surface.sink.reset_buffers();
                }
                surface.color.night = night;
                changed = true;
            }
        }
        if changed {
            self.schedule_repaint_all();
        }
    }

    /// Looks at the clock and shows what it says, now and from now on.
    pub(crate) fn night_light_refresh(&mut self) {
        if let Some(token) = self.night_light.timer.take() {
            self.handle.remove(token);
        }
        let Some(wait) = self.night_light_step(Instant::now()) else {
            return;
        };
        let timer = self.handle.insert_source(Timer::from_duration(wait), |_, _, state| {
            match state.night_light_step(Instant::now()) {
                Some(wait) => TimeoutAction::ToDuration(wait),
                None => {
                    state.night_light.timer = None;
                    TimeoutAction::Drop
                }
            }
        });
        match timer {
            Ok(token) => self.night_light.timer = Some(token),
            Err(err) => debug!("night light: no timer, it follows the clock only when something else changes: {err}"),
        }
    }

    /// `[night_light]` was loaded or has changed: a difference shows over a moment, not at once
    /// (except the first time, when Skarn starts).
    pub(crate) fn night_light_apply_config(&mut self) {
        self.night_light.fade = Some((self.night_light.shown, Instant::now()));
        self.night_light_refresh();
    }

    /// A new output is up: it gets what the others show.
    pub(crate) fn night_light_output_added(&mut self) {
        if self.night_light.started {
            self.night_light_refresh();
        }
    }

    /// The `night-light` action: on, off or the other of what shows now, whatever the schedule
    /// says, until the schedule says the same (with `enabled = false` it never says "on", so
    /// there the action alone decides).
    pub fn night_light_action(&mut self, state: Toggle) -> Result<ActionReply, ErrorBody> {
        let config = &self.config.night_light;
        let scheduled = scheduled(config, config.place(&self.config), &self.night_light.moment());
        let now = match self.night_light.forced {
            Some(forced) => forced.on,
            None => scheduled > 0.0,
        };
        let on = state.apply(now);
        info!(state = state.as_str(), on, "night light requested");
        self.night_light.forced = Some(Forced { on, met_night: false });
        self.night_light.fade = Some((self.night_light.shown, Instant::now()));
        self.night_light_refresh();
        Ok(ActionReply::default())
    }
}

#[cfg(test)]
mod tests;
