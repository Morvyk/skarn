use std::time::{Duration, Instant};

use skarn_ipc::action::Toggle;

use super::*;
use crate::{
    config::parse,
    input::seat_tests::{Harness, Watchdog},
};

fn night(text: &str) -> NightLightConfig {
    parse(text).unwrap_or_else(|err| panic!("{text}: {err}")).night_light
}

fn at(hours: u32, minutes: u32) -> Moment {
    Moment {
        minute: f64::from(hours * 60 + minutes),
        day_of_year: 80,
        utc_offset: 0.0,
    }
}

#[test]
fn the_table_parses_and_is_checked() {
    let default = NightLightConfig::default();
    assert_eq!(night(""), default);
    assert!(!default.enabled, "off unless asked for");
    assert!(!default.hdr, "real HDR content is left alone unless asked for");
    assert_eq!((default.from, default.until), (ClockTime(20 * 60), ClockTime(7 * 60)));

    let config = night(
        "[night_light]\nenabled = true\ntemperature = 3000\nschedule = \"sun\"\nfrom = \"21:30\"\nuntil = \"6:05\"\n\
         latitude = 59.33\nlongitude = 18.07\ntransition_minutes = 0\nhdr = true\n",
    );
    assert_eq!(
        config,
        NightLightConfig {
            enabled: true,
            temperature: 3000,
            schedule: Schedule::Sun,
            from: ClockTime(21 * 60 + 30),
            until: ClockTime(6 * 60 + 5),
            latitude: Some(59.33),
            longitude: Some(18.07),
            transition_minutes: 0,
            hdr: true,
        }
    );
    // It reads back as the file would write it.
    let written = serde_json::to_value(&config).unwrap();
    assert_eq!((written["from"].as_str(), written["until"].as_str()), (Some("21:30"), Some("06:05")));
    assert_eq!(serde_json::from_value::<NightLightConfig>(written).unwrap(), config);
    assert!(serde_json::to_value(NightLightConfig::default()).unwrap().get("latitude").is_none());

    let error = |text: &str| parse(text).unwrap_err().to_string();
    assert!(error("[night_light]\ntemperature = 1000\n").contains("outside 1700 ..= 6500"));
    assert!(error("[night_light]\ntemperature = 7000\n").contains("outside 1700 ..= 6500"));
    assert!(error("[night_light]\ntransition_minutes = 181\n").contains("outside 0 ..= 180"));
    assert!(error("[night_light]\nlatitude = 59.33\n").contains("set both or neither"));
    assert!(error("[night_light]\nlatitude = 91.0\nlongitude = 0.0\n").contains("outside -90 ..= 90"));
    assert!(error("[night_light]\nschedule = \"dusk\"\n").contains("unknown variant"));
    for bad in ["24:00", "7", "07:5", "07:60", "7pm", "07:00:00", "-1:00", ""] {
        let err = error(&format!("[night_light]\nfrom = {bad:?}\n"));
        assert!(err.contains("is not a time of the day"), "{bad}: {err}");
    }
    assert!(error("[night_light]\nwarmth = 1\n").contains("unknown field"));
}

#[test]
fn a_night_between_two_times() {
    let (from, until, ramp) = (20.0 * 60.0, 7.0 * 60.0, 30.0);
    let strength = |hours: u32, minutes: u32| night_strength(f64::from(hours * 60 + minutes), from, until, ramp);
    // By day nothing, and nothing yet at the minute the night begins.
    assert_eq!(strength(12, 0), 0.0);
    assert_eq!(strength(19, 59), 0.0);
    assert_eq!(strength(20, 0), 0.0);
    // It comes over the first half hour...
    assert!((strength(20, 15) - 0.5).abs() < 1e-6);
    assert_eq!(strength(20, 30), 1.0);
    // ... stays past midnight ...
    assert_eq!(strength(23, 59), 1.0);
    assert_eq!(strength(0, 0), 1.0);
    assert_eq!(strength(6, 30), 1.0);
    // ... and has gone by the minute the night ends.
    assert!((strength(6, 45) - 0.5).abs() < 1e-6);
    assert_eq!(strength(7, 0), 0.0);
    assert_eq!(strength(7, 1), 0.0);

    // A night inside one day, without a ramp.
    assert_eq!(night_strength(60.0, 30.0, 90.0, 0.0), 1.0);
    assert_eq!(night_strength(29.0, 30.0, 90.0, 0.0), 0.0);
    assert_eq!(night_strength(90.0, 30.0, 90.0, 0.0), 0.0);
    // One shorter than its two ramps never becomes a full night.
    assert!((night_strength(50.0, 30.0, 70.0, 30.0) - 20.0 / 30.0).abs() < 1e-6);
    // One of no length is no night.
    assert_eq!(night_strength(100.0, 100.0, 100.0, 30.0), 0.0);
    assert_eq!(night_strength(500.0, 100.0, 100.0, 0.0), 0.0);
}

#[test]
fn the_sun_rises_and_sets_where_it_does() {
    let times = |day, latitude, longitude| match sun(day, latitude, longitude) {
        Sun::Times { rise, set } => (rise, set),
        other => panic!("{other:?}"),
    };
    let near = |got: f64, hours: f64, minutes: f64| (got - (hours * 60.0 + minutes)).abs() < 6.0;

    // Stockholm at midsummer: up at 03:31 and down at 22:08 local summer time (UTC+2).
    let (rise, set) = times(172, 59.33, 18.07);
    assert!(near(rise, 1.0, 31.0) && near(set, 20.0, 8.0), "{rise} {set}");
    // London on the shortest day: 08:04 to 15:53 UTC.
    let (rise, set) = times(355, 51.5074, -0.1278);
    assert!(near(rise, 8.0, 4.0) && near(set, 15.0, 53.0), "{rise} {set}");
    // Quito at the March equinox, on the equator and 78.5° west: 06:15 to 18:21 local (UTC-5).
    let (rise, set) = times(80, -0.18, -78.47);
    assert!(near(rise, 11.0, 15.0) && near(set, 23.0, 21.0), "{rise} {set}");
    // Sydney on the southern midsummer day: 05:41 to 20:05 local (UTC+11), so the sunrise is at
    // 18:41 of the UTC day before, 5 h 19 min before its midnight.
    let (rise, set) = times(356, -33.87, 151.21);
    assert!(near(rise, -5.0, -19.0) && near(set, 9.0, 5.0), "{rise} {set}");

    // Tromsø: midnight sun in June, polar night in December.
    assert_eq!(sun(172, 69.65, 18.96), Sun::Up);
    assert_eq!(sun(355, 69.65, 18.96), Sun::Down);
    // The poles themselves divide by nothing.
    assert_eq!(sun(172, 90.0, 0.0), Sun::Up);
    assert_eq!(sun(172, -90.0, 0.0), Sun::Down);
}

#[test]
fn the_schedule_says_when_it_is_night() {
    let mut config = NightLightConfig {
        enabled: true,
        transition_minutes: 0,
        ..NightLightConfig::default()
    };
    assert_eq!(scheduled(&config, None, &at(12, 0)), 0.0);
    assert_eq!(scheduled(&config, None, &at(22, 0)), 1.0);
    assert_eq!(scheduled(&config, None, &at(3, 0)), 1.0);

    // Off is off at any hour, whatever the schedule.
    for schedule in [Schedule::Times, Schedule::Sun, Schedule::Always] {
        let off = NightLightConfig {
            enabled: false,
            schedule,
            ..config.clone()
        };
        assert_eq!(scheduled(&off, Some((59.33, 18.07)), &at(22, 0)), 0.0);
    }

    config.schedule = Schedule::Always;
    assert_eq!(scheduled(&config, None, &at(12, 0)), 1.0);

    // By the sun, in Stockholm at midsummer on a clock two hours ahead of UTC: light at ten in
    // the evening, dark at half past ten, light again before four.
    config.schedule = Schedule::Sun;
    let stockholm = Some((59.33, 18.07));
    let summer = |hours: u32, minutes: u32| Moment {
        minute: f64::from(hours * 60 + minutes),
        day_of_year: 172,
        utc_offset: 120.0,
    };
    assert_eq!(scheduled(&config, stockholm, &summer(22, 0)), 0.0);
    assert_eq!(scheduled(&config, stockholm, &summer(22, 30)), 1.0);
    assert_eq!(scheduled(&config, stockholm, &summer(1, 0)), 1.0);
    assert_eq!(scheduled(&config, stockholm, &summer(3, 50)), 0.0);
    assert_eq!(scheduled(&config, stockholm, &summer(12, 0)), 0.0);
    // Where the sun does not set there is no night, and where it does not rise no day.
    let tromso = Some((69.65, 18.96));
    assert_eq!(scheduled(&config, tromso, &summer(0, 0)), 0.0);
    let winter = Moment {
        minute: 720.0,
        day_of_year: 355,
        utc_offset: 60.0,
    };
    assert_eq!(scheduled(&config, tromso, &winter), 1.0);
    // Without a place it goes by the times.
    assert_eq!(scheduled(&config, None, &summer(22, 0)), 1.0);
    assert_eq!(scheduled(&config, None, &summer(12, 0)), 0.0);
}

#[test]
fn the_place_is_the_tables_own_or_the_weathers() {
    let config = parse("[night_light]\nschedule = \"sun\"\n").unwrap();
    assert_eq!(config.night_light.place(&config), None);
    assert!(config.night_light.describe(&config).contains("no latitude and longitude"));

    let config = parse("[night_light]\nschedule = \"sun\"\n[panel.weather]\nlatitude = 1.5\nlongitude = 2.5\n").unwrap();
    assert_eq!(config.night_light.place(&config), Some((1.5, 2.5)));

    let config = parse(
        "[night_light]\nschedule = \"sun\"\nlatitude = 59.33\nlongitude = 18.07\n[panel.weather]\nlatitude = 1.5\nlongitude = 2.5\n",
    )
    .unwrap();
    assert_eq!(config.night_light.place(&config), Some((59.33, 18.07)));
    assert!(config.night_light.describe(&config).contains("sunset to sunrise at 59.33, 18.07"));
}

#[test]
fn the_temperature_follows_the_strength() {
    assert_eq!(kelvin_at(0.0, 3000), 6500.0);
    assert_eq!(kelvin_at(1.0, 3000), 3000.0);
    assert_eq!(kelvin_at(0.5, 3000), 4750.0);
    assert_eq!(kelvin_at(2.0, 3000), 3000.0);
    assert_eq!(kelvin_at(1.0, 6500), 6500.0);
    // Whatever the number, never colder than daylight nor warmer than the model reaches.
    assert_eq!(kelvin_at(1.0, 9000), 6500.0);
    assert_eq!(kelvin_at(1.0, 100), 1700.0);
}

#[test]
fn the_actions_word_lasts_until_the_schedule_agrees() {
    let on = Some(Forced { on: true, met_night: false });
    let off = Some(Forced { on: false, met_night: false });
    // Off in the evening: through the night, gone by day.
    assert_eq!(settle(off, 1.0), off);
    assert_eq!(settle(off, 0.4), off);
    assert_eq!(settle(off, 0.0), None);
    // On in the afternoon: until the night is a full one.
    assert_eq!(settle(on, 0.0), on);
    let dusk = settle(on, 0.3);
    assert_eq!(dusk, Some(Forced { on: true, met_night: true }));
    assert_eq!(settle(dusk, 1.0), None);
    // Or, when the night is too short to become one, until it is over.
    assert_eq!(settle(dusk, 0.6), dusk);
    assert_eq!(settle(dusk, 0.0), None);
    assert_eq!(settle(None, 0.5), None);
}

/// The state's own night light, on a clock the test sets.
struct Rig {
    harness: Harness,
    began: Instant,
}

impl Rig {
    fn new(config: &str, clock: Moment) -> Option<Rig> {
        let mut harness = Harness::new()?;
        harness.state.night_light.clock = Some(clock);
        harness.state.config = parse(config).unwrap();
        harness.state.night_light_apply_config();
        Some(Rig {
            harness,
            began: Instant::now(),
        })
    }

    fn clock(&mut self, clock: Moment) {
        self.harness.state.night_light.clock = Some(clock);
    }

    /// One look at the clock, `after` the rig began.
    fn step(&mut self, after: Duration) -> Option<Duration> {
        self.harness.state.night_light_step(self.began + after)
    }

    fn shown(&self) -> f32 {
        self.harness.state.night_light.shown()
    }

    fn act(&mut self, state: Toggle) {
        self.harness.state.night_light_action(state).unwrap();
        // The fade the action began is timed from now.
        self.began = Instant::now();
    }
}

const TIMES: &str = "[night_light]\nenabled = true\ntemperature = 3000\ntransition_minutes = 30\n";

#[test]
fn it_follows_the_clock() {
    let _watchdog = Watchdog::new("it_follows_the_clock");
    let Some(mut rig) = Rig::new(TIMES, at(12, 0)) else { return };
    assert_eq!(rig.shown(), 0.0);
    assert!(rig.harness.state.night_light.timer.is_some(), "a schedule is watched");

    // By day the clock is looked at once a minute.
    assert_eq!(rig.step(Duration::ZERO), Some(WATCH));
    // While day becomes night, every few seconds.
    rig.clock(at(20, 15));
    assert_eq!(rig.step(Duration::ZERO), Some(RAMP_STEP));
    assert!((rig.shown() - 0.5).abs() < 1e-6, "the schedule's own change shows at once");
    rig.clock(at(23, 0));
    assert_eq!(rig.step(Duration::ZERO), Some(WATCH));
    assert_eq!(rig.shown(), 1.0);
    rig.clock(at(7, 0));
    assert_eq!(rig.step(Duration::ZERO), Some(WATCH));
    assert_eq!(rig.shown(), 0.0);
}

#[test]
fn it_starts_as_the_clock_says_and_without_a_schedule_waits_for_nothing() {
    let _watchdog = Watchdog::new("it_starts_as_the_clock_says");
    // Started at night: night at once, not faded in.
    let Some(rig) = Rig::new(TIMES, at(23, 0)) else { return };
    assert_eq!(rig.shown(), 1.0);
    // (One harness at a time.)
    drop(rig);

    // Off: no timer runs.
    let Some(mut rig) = Rig::new("", at(23, 0)) else { return };
    assert_eq!(rig.shown(), 0.0);
    assert!(rig.harness.state.night_light.timer.is_none());
    assert_eq!(rig.step(Duration::ZERO), None);
    drop(rig);

    // Always on: nothing to wait for either.
    let Some(mut rig) = Rig::new("[night_light]\nenabled = true\nschedule = \"always\"\n", at(12, 0)) else { return };
    assert_eq!(rig.shown(), 1.0);
    assert_eq!(rig.step(Duration::ZERO), None);
}

#[test]
fn the_action_fades_and_gives_way_to_the_schedule() {
    let _watchdog = Watchdog::new("the_action_fades_and_gives_way_to_the_schedule");
    let Some(mut rig) = Rig::new(TIMES, at(15, 0)) else { return };

    // On in the afternoon: it comes over a moment, not at once.
    rig.act(Toggle::Toggle);
    assert!(rig.shown() < 0.1, "{}", rig.shown());
    assert_eq!(rig.step(FADE / 2), Some(FADE_STEP));
    assert!((rig.shown() - 0.5).abs() < 0.05, "{}", rig.shown());
    assert_eq!(rig.step(FADE * 2), Some(WATCH));
    assert_eq!(rig.shown(), 1.0);
    // It stays through dusk, and the schedule has it back once the night is a full one.
    rig.clock(at(20, 10));
    rig.step(FADE * 3);
    assert_eq!(rig.shown(), 1.0);
    assert!(rig.harness.state.night_light.forced.is_some());
    rig.clock(at(21, 0));
    rig.step(FADE * 4);
    assert_eq!(rig.shown(), 1.0);
    assert_eq!(rig.harness.state.night_light.forced, None);
    rig.clock(at(8, 0));
    rig.step(FADE * 5);
    assert_eq!(rig.shown(), 0.0);

    // Off in the evening: off all night, back the next evening.
    rig.clock(at(22, 0));
    rig.step(FADE * 6);
    assert_eq!(rig.shown(), 1.0);
    rig.act(Toggle::Toggle);
    assert_eq!(rig.step(FADE * 2), Some(WATCH));
    assert_eq!(rig.shown(), 0.0);
    rig.clock(at(3, 0));
    rig.step(FADE * 3);
    assert_eq!(rig.shown(), 0.0);
    rig.clock(at(9, 0));
    rig.step(FADE * 4);
    assert_eq!(rig.harness.state.night_light.forced, None);
    rig.clock(at(22, 0));
    rig.step(FADE * 5);
    assert_eq!(rig.shown(), 1.0);

    // "on" twice is on; "off" is off.
    rig.act(Toggle::On);
    rig.act(Toggle::On);
    rig.step(FADE * 2);
    assert_eq!(rig.shown(), 1.0);
    rig.act(Toggle::Off);
    rig.step(FADE * 2);
    assert_eq!(rig.shown(), 0.0);
}

#[test]
fn without_a_schedule_the_action_alone_decides() {
    let _watchdog = Watchdog::new("without_a_schedule_the_action_alone_decides");
    let Some(mut rig) = Rig::new("", at(12, 0)) else { return };
    rig.act(Toggle::Toggle);
    assert!(rig.harness.state.night_light.timer.is_some(), "the fade is stepped");
    assert_eq!(rig.step(FADE * 2), None, "and then nothing changes by itself");
    assert_eq!(rig.shown(), 1.0);
    // A day and a night later it is still on.
    rig.clock(at(3, 0));
    assert_eq!(rig.step(FADE * 3), None);
    assert_eq!(rig.shown(), 1.0);
    rig.act(Toggle::Toggle);
    assert_eq!(rig.step(FADE * 2), None);
    assert_eq!(rig.shown(), 0.0);
    assert_eq!(rig.harness.state.night_light.forced, None, "off is what no schedule says too");
}

#[test]
fn a_new_config_shows_over_a_moment() {
    let _watchdog = Watchdog::new("a_new_config_shows_over_a_moment");
    let Some(mut rig) = Rig::new("", at(23, 0)) else { return };
    assert_eq!(rig.shown(), 0.0);
    rig.harness.state.config = parse(TIMES).unwrap();
    rig.harness.state.night_light_apply_config();
    rig.began = Instant::now();
    assert!(rig.shown() < 0.1, "{}", rig.shown());
    assert_eq!(rig.step(FADE / 2), Some(FADE_STEP));
    assert!(rig.shown() > 0.3 && rig.shown() < 0.7, "{}", rig.shown());
    assert_eq!(rig.step(FADE * 2), Some(WATCH));
    assert_eq!(rig.shown(), 1.0);
    // The same config again changes nothing.
    rig.harness.state.night_light_apply_config();
    assert_eq!(rig.shown(), 1.0);
}
