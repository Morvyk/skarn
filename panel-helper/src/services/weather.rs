//! The weather (01 §6.3.7, §7.3.7): where the user is, the forecast from Open-Meteo, and the two
//! caches that keep both across restarts and failures.
//!
//! **The place.** `[panel.weather] latitude/longitude` are used as they are (named by `place`
//! when that is set); else `place` is geocoded through Open-Meteo; else, with `ip_location`, the
//! place is looked up once by IP address (`ipinfo.io`, as the port does). A looked-up place is
//! kept in `weather-place.json` with the query it answers (the port's format, so DEL.3 can import
//! it), and is asked again only when the setting changes. Neither → `NoPlace`.
//!
//! **The forecast** uses the port's parameters (current temperature, humidity, WMO code and
//! day/night; 48 hours; today's high and low), parsed here into the proto's `Weather`, of which
//! the next 24 hours from the answer's current hour are sent. The last good one is kept in
//! `weather.json` with its place and units; when a fetch fails it is sent again with `stale`
//! (Skarn draws the yellow stamp), and without one the state is `Failed`.
//!
//! **When.** At start and after a change of the place or units, when the kept forecast is older
//! than `refresh_minutes`; then every `refresh_minutes`; when Skarn starts showing the weather
//! (`Watch.WEATHER`) and the data is that old; and on `WeatherRefresh` (at most every
//! [`REFRESH_PATIENCE`]). A failure is tried again after 1 min, doubling up to `refresh_minutes`.
//!
//! **Seams** (contract §1.7): `SKARN_PANEL_WEATHER_URL`, `…_GEOCODE_URL` and `…_GEO_URL` replace
//! the three requests (a fixture is the whole answer; no query is added). While a forecast URL is
//! set, a lookup whose own URL is not set is not made — a test never asks the network where it is —
//! and the answer's coordinates name the place. With `SKARN_PANEL_OFFLINE=1` nothing but files is
//! read: the cache, or `Failed`.
//!
//! The location is never logged at `info` or above (01 §9.4): neither a place, nor coordinates,
//! nor a URL that carries them.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use skarn_panel_proto::common::{Unavailable, bounds};
use skarn_panel_proto::panel::{
    Answer, Current, Domain, Failure, Hour, Object, Req, Service, ServiceState, TemperatureUnits, WatchSet, Weather,
    WeatherSettings, WeatherState,
};
use tokio::time::Instant;

use super::ServiceCx;
use super::http::{Http, HttpError, encode_query};
use crate::persist::{Debounced, Loaded, load_json};
use crate::{Dirs, Publisher, Seams};

/// The forecast (the port's parameters, with the hourly day flag Open-Meteo also has); the
/// coordinates and the units are appended.
const FORECAST_URL: &str = "https://api.open-meteo.com/v1/forecast?current=temperature_2m,relative_humidity_2m,\
                            weather_code,is_day&hourly=temperature_2m,weather_code,is_day&daily=temperature_2m_max,\
                            temperature_2m_min&timezone=auto&forecast_days=2";

/// A place name's coordinates; the name is appended.
const GEOCODE_URL: &str = "https://geocoding-api.open-meteo.com/v1/search?count=1&format=json&name=";

/// The place of this machine's IP address.
const IP_URL: &str = "https://ipinfo.io/json";

/// The largest forecast read (a real one is some 3 KiB).
pub const FORECAST_CAP: usize = 512 * 1024;

/// The largest answer of a place lookup.
pub const LOOKUP_CAP: usize = 64 * 1024;

/// Hours of the forecast sent.
pub const HOURS: usize = 24;

/// A `WeatherRefresh` within this long of the last attempt fetches nothing: a user clicking the
/// card twice, or two outputs opening it, make one request.
pub const REFRESH_PATIENCE: Duration = Duration::from_secs(30);

/// The first wait after a failure; it doubles up to `refresh_minutes`.
pub const RETRY: Duration = Duration::from_secs(60);

/// The file of the place a lookup found, in the state directory (01 §7.4).
pub const PLACE_FILE: &str = "weather-place.json";

/// The file of the last good forecast.
pub const FORECAST_FILE: &str = "weather.json";

/// The service: runs until the helper ends.
pub async fn run(cx: ServiceCx) {
    let mut config = cx.config.clone();
    let mut watch = cx.watch.clone();
    let settings = config.borrow_and_update().weather.clone();
    let mut watched = watch.borrow_and_update().contains(WatchSet::WEATHER);
    let mut weather = WeatherService::start(&cx, Http::new(&cx.seams)).await;
    weather.configure(settings).await;
    loop {
        let next = weather.next;
        let due = async move {
            match next {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            changed = config.changed() => {
                if changed.is_err() {
                    return;
                }
                let settings = config.borrow_and_update().weather.clone();
                weather.configure(settings).await;
            }
            changed = watch.changed() => {
                if changed.is_err() {
                    return;
                }
                let now = watch.borrow_and_update().contains(WatchSet::WEATHER);
                if now && !watched {
                    weather.update(false).await;
                }
                watched = now;
            }
            request = cx.next_request() => {
                let Some(request) = request else { return };
                match request.body {
                    Req::WeatherRefresh if weather.settings.is_none() => {
                        request.reply.send(Err(Failure::Unavailable(Service::Weather)));
                    }
                    Req::WeatherRefresh => {
                        // Answered at once: a fetch may take longer than Skarn waits for a reply,
                        // and its result arrives as the object anyway.
                        request.reply.send(Ok(Answer::Ok));
                        if weather.last_attempt.is_none_or(|at| at.elapsed() >= REFRESH_PATIENCE) {
                            weather.update(true).await;
                        }
                    }
                    other => {
                        request.reply.send(Err(Failure::Invalid(format!("not a weather request: {other:?}"))));
                    }
                }
            }
            () = due => weather.update(false).await,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The files
// ---------------------------------------------------------------------------------------------

/// A place with its coordinates.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Place {
    pub name: String,
    pub latitude: f64,
    pub longitude: f64,
}

impl Place {
    fn same_spot(&self, other: &Place) -> bool {
        (self.latitude - other.latitude).abs() < 1e-6 && (self.longitude - other.longitude).abs() < 1e-6
    }
}

/// `weather-place.json`: the port's format (`{query, source, name, latitude, longitude}`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PlaceFile {
    /// The place name looked up; `""` for the IP lookup.
    pub query: String,
    /// `geocode` or `ip`.
    pub source: String,
    pub name: String,
    pub latitude: f64,
    pub longitude: f64,
}

/// `weather.json`: the last good forecast, for which place and in which units.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ForecastFile {
    pub fetched_unix_s: i64,
    /// `celsius` or `fahrenheit`.
    pub units: String,
    pub place: Place,
    pub forecast: Forecast,
}

/// A forecast, parsed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Forecast {
    pub current: Current,
    pub today_max: Option<f32>,
    pub today_min: Option<f32>,
    /// From the answer's current hour, at most [`HOURS`].
    pub hourly: Vec<Hour>,
}

fn units_name(units: TemperatureUnits) -> &'static str {
    match units {
        TemperatureUnits::Celsius => "celsius",
        TemperatureUnits::Fahrenheit => "fahrenheit",
    }
}

// ---------------------------------------------------------------------------------------------
// The service's state
// ---------------------------------------------------------------------------------------------

/// Where the forecast is for.
#[derive(Clone, Debug, PartialEq)]
enum Spot {
    Place(Place),
    /// A fixture forecast URL and no place: the answer's coordinates name it.
    Fixture,
    /// Nothing says where: "Set the weather place in the config".
    NoPlace,
}

/// Why a round gave nothing.
#[derive(Debug)]
enum Trouble {
    Http(HttpError),
    /// The answer was not what was asked for.
    Answer(String),
}

impl std::fmt::Display for Trouble {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Trouble::Http(err) => err.fmt(f),
            Trouble::Answer(what) => f.write_str(what),
        }
    }
}

struct WeatherService {
    publish: Publisher,
    seams: Arc<Seams>,
    http: Http,
    settings: Option<WeatherSettings>,
    spot: Option<Spot>,
    /// The last looked-up place, as `weather-place.json` holds it.
    place_file: Option<PlaceFile>,
    place_writer: Debounced<PlaceFile>,
    /// The last good forecast, as `weather.json` holds it; shown when its place and units are
    /// the configured ones.
    forecast: Option<ForecastFile>,
    forecast_writer: Debounced<ForecastFile>,
    /// The last round failed.
    stale: bool,
    /// Rounds failed in a row, for the retry's wait.
    failures: u32,
    /// Shown when there is no forecast to show.
    empty: WeatherState,
    next: Option<Instant>,
    last_attempt: Option<Instant>,
    sent: Option<Weather>,
    status: Option<ServiceState>,
}

impl WeatherService {
    /// The service with both files read (on the blocking pool).
    async fn start(cx: &ServiceCx, http: Http) -> WeatherService {
        let dirs: Arc<Dirs> = cx.dirs.clone();
        let place_path = dirs.state.join(PLACE_FILE);
        let forecast_path = dirs.state.join(FORECAST_FILE);
        let (place_file, forecast) = {
            let (place_path, forecast_path) = (place_path.clone(), forecast_path.clone());
            tokio::task::spawn_blocking(move || (load::<PlaceFile>(place_path), load::<ForecastFile>(forecast_path)))
                .await
                .unwrap_or((None, None))
        };
        WeatherService {
            publish: cx.publish.clone(),
            seams: cx.seams.clone(),
            http,
            settings: None,
            spot: None,
            place_file,
            place_writer: Debounced::new(place_path, &cx.persist),
            forecast,
            forecast_writer: Debounced::new(forecast_path, &cx.persist),
            stale: false,
            failures: 0,
            empty: WeatherState::Loading,
            next: None,
            last_attempt: None,
            sent: None,
            status: None,
        }
    }

    fn set_status(&mut self, state: ServiceState) {
        if self.status.as_ref() != Some(&state) {
            self.publish.status(Service::Weather, state.clone());
            self.status = Some(state);
        }
    }

    /// Applies `[panel.weather]` (the `Hello`'s, then each reload's).
    async fn configure(&mut self, settings: Option<WeatherSettings>) {
        if self.status.is_some() && settings == self.settings {
            return;
        }
        let Some(new) = settings else {
            self.settings = None;
            self.spot = None;
            self.next = None;
            self.sent = None;
            self.set_status(ServiceState::Disabled);
            self.publish.snapshot(Domain::Weather, []);
            return;
        };
        let where_from = |s: &WeatherSettings| (s.place.clone(), s.coordinates, s.ip_location);
        if self.settings.as_ref().map(where_from) != Some(where_from(&new)) {
            self.spot = None;
            self.stale = false;
            self.failures = 0;
        }
        if self.settings.as_ref().map(|s| s.units) != Some(new.units) {
            self.stale = false;
            self.failures = 0;
        }
        self.settings = Some(new);
        self.empty = WeatherState::Loading;
        self.set_status(if self.http.installed() {
            ServiceState::Ready
        } else {
            ServiceState::Unavailable {
                reason: Unavailable::NotInstalled,
                detail: "curl is not installed".into(),
            }
        });
        self.update(false).await;
    }

    /// The kept forecast when it is for the configured place and units.
    fn shown(&self) -> Option<&ForecastFile> {
        let settings = self.settings.as_ref()?;
        let forecast = self.forecast.as_ref()?;
        let place_fits = match self.spot.as_ref()? {
            Spot::Place(place) => place.same_spot(&forecast.place),
            Spot::Fixture => true,
            Spot::NoPlace => false,
        };
        (place_fits && forecast.units == units_name(settings.units)).then_some(forecast)
    }

    /// The age of the shown forecast, `None` without one.
    fn age(&self) -> Option<Duration> {
        let fetched = self.shown()?.fetched_unix_s;
        Some(Duration::from_secs(now_unix().saturating_sub(fetched).max(0) as u64))
    }

    fn refresh_every(&self) -> Duration {
        let minutes = self.settings.as_ref().map_or(15, |s| s.refresh_minutes.max(1));
        Duration::from_secs(u64::from(minutes) * 60)
    }

    /// Sends the weather if it changed.
    fn send(&mut self) {
        let Some(settings) = &self.settings else { return };
        let weather = match self.shown() {
            Some(file) => Weather {
                state: WeatherState::Ok,
                place: bounded(&file.place.name),
                units: settings.units,
                current: Some(file.forecast.current),
                today_max: file.forecast.today_max,
                today_min: file.forecast.today_min,
                hourly: file.forecast.hourly.iter().take(HOURS).copied().collect(),
                fetched_unix_s: Some(file.fetched_unix_s),
                stale: self.stale,
            },
            None => Weather {
                state: self.empty,
                place: match &self.spot {
                    Some(Spot::Place(place)) => bounded(&place.name),
                    _ => String::new(),
                },
                units: settings.units,
                current: None,
                today_max: None,
                today_min: None,
                hourly: Vec::new(),
                fetched_unix_s: None,
                stale: false,
            },
        };
        if self.sent.as_ref() != Some(&weather) {
            self.publish.upsert(Object::Weather(weather.clone()));
            self.sent = Some(weather);
        }
    }

    /// One round: finds the place when it is not known, then fetches the forecast when the kept
    /// one is older than `refresh_minutes` (or at once with `force`), and sends the result.
    async fn update(&mut self, force: bool) {
        let Some(settings) = self.settings.clone() else { return };
        self.next = None;
        if self.spot.is_none() {
            self.send();
            self.last_attempt = Some(Instant::now());
            match self.find_place(&settings).await {
                Ok(spot) => self.spot = Some(spot),
                Err(trouble) => return self.failed(trouble),
            }
        }
        if self.spot == Some(Spot::NoPlace) {
            self.empty = WeatherState::NoPlace;
            self.set_status(ServiceState::Unavailable {
                reason: Unavailable::NoPlace,
                detail: "no place, coordinates or IP lookup in [panel.weather]".into(),
            });
            return self.send();
        }
        let every = self.refresh_every();
        if let Some(age) = self.age().filter(|age| !force && *age < every) {
            self.next = Some(Instant::now() + (every - age));
            return self.send();
        }
        self.send();
        self.last_attempt = Some(Instant::now());
        match self.fetch(&settings).await {
            Ok(file) => {
                tracing::debug!("weather: a new forecast");
                self.forecast_writer.set(file.clone());
                self.forecast = Some(file);
                self.stale = false;
                self.failures = 0;
                if self.http.installed() {
                    self.set_status(ServiceState::Ready);
                }
                self.next = Some(Instant::now() + every);
                self.send();
            }
            Err(trouble) => self.failed(trouble),
        }
    }

    /// A round failed: the kept forecast is sent as stale, or `Failed`, and another round is
    /// planned (none when it cannot succeed: offline, no curl).
    fn failed(&mut self, trouble: Trouble) {
        tracing::warn!("weather: {trouble}");
        self.stale = true;
        self.empty = WeatherState::Failed;
        self.failures = self.failures.saturating_add(1);
        match trouble {
            Trouble::Http(HttpError::Offline) => self.set_status(ServiceState::Unavailable {
                reason: Unavailable::Offline,
                detail: "SKARN_PANEL_OFFLINE=1".into(),
            }),
            Trouble::Http(HttpError::NotInstalled) => self.set_status(ServiceState::Unavailable {
                reason: Unavailable::NotInstalled,
                detail: "curl is not installed".into(),
            }),
            _ => {
                let wait = RETRY
                    .saturating_mul(1 << self.failures.saturating_sub(1).min(16))
                    .min(self.refresh_every());
                self.next = Some(Instant::now() + wait);
            }
        }
        self.send();
    }

    /// Where the forecast is for (01 §7.3.7): coordinates, else a geocoded name, else the IP's
    /// place; a looked-up place from `weather-place.json` when it answers the same question.
    async fn find_place(&mut self, settings: &WeatherSettings) -> Result<Spot, Trouble> {
        let name = settings.place.as_deref().map(str::trim).unwrap_or("");
        if let Some((latitude, longitude)) = settings.coordinates {
            let name = if name.is_empty() {
                coordinates_name(latitude, longitude)
            } else {
                name.to_owned()
            };
            return Ok(Spot::Place(Place {
                name,
                latitude,
                longitude,
            }));
        }
        let fixture = self.seams.weather_url.is_some();
        let (source, seam, url) = if !name.is_empty() {
            (
                "geocode",
                &self.seams.geocode_url,
                format!("{GEOCODE_URL}{}", encode_query(name)),
            )
        } else if settings.ip_location {
            ("ip", &self.seams.geo_url, IP_URL.to_owned())
        } else {
            return Ok(if fixture { Spot::Fixture } else { Spot::NoPlace });
        };
        let kept = self.place_file.as_ref().filter(|file| {
            file.query == name && file.source == source && valid_coordinates(file.latitude, file.longitude)
        });
        if let Some(file) = kept {
            return Ok(Spot::Place(Place {
                name: file.name.clone(),
                latitude: file.latitude,
                longitude: file.longitude,
            }));
        }
        let url = match seam {
            Some(seam) => seam.clone(),
            // A test never asks the network where it is.
            None if fixture => return Ok(Spot::Fixture),
            None => url,
        };
        let body = self.http.get(&url, LOOKUP_CAP).await.map_err(Trouble::Http)?;
        let place = match source {
            "geocode" => parse_geocode(&body),
            _ => parse_ipinfo(&body),
        }
        .ok_or_else(|| Trouble::Answer(format!("the {source} lookup found no place")))?;
        let file = PlaceFile {
            query: name.to_owned(),
            source: source.to_owned(),
            name: place.name.clone(),
            latitude: place.latitude,
            longitude: place.longitude,
        };
        self.place_writer.set(file.clone());
        self.place_file = Some(file);
        Ok(Spot::Place(place))
    }

    /// The forecast for the known place.
    async fn fetch(&self, settings: &WeatherSettings) -> Result<ForecastFile, Trouble> {
        let url = match (&self.seams.weather_url, &self.spot) {
            (Some(seam), _) => seam.clone(),
            (None, Some(Spot::Place(place))) => forecast_url(place, settings.units),
            (None, _) => return Err(Trouble::Answer("no place to fetch the weather for".into())),
        };
        let body = self.http.get(&url, FORECAST_CAP).await.map_err(Trouble::Http)?;
        let (forecast, answered) = parse_forecast(&body).map_err(Trouble::Answer)?;
        let place = match &self.spot {
            Some(Spot::Place(place)) => place.clone(),
            _ => {
                let (latitude, longitude) = answered.unwrap_or((0.0, 0.0));
                Place {
                    name: answered.map_or_else(String::new, |(lat, lon)| coordinates_name(lat, lon)),
                    latitude,
                    longitude,
                }
            }
        };
        Ok(ForecastFile {
            fetched_unix_s: now_unix(),
            units: units_name(settings.units).to_owned(),
            place,
            forecast,
        })
    }
}

fn load<T: serde::de::DeserializeOwned>(path: PathBuf) -> Option<T> {
    match load_json::<T>(&path) {
        Loaded::Read(value) => Some(value),
        Loaded::Missing | Loaded::Corrupt { .. } => None,
    }
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() as i64)
}

/// A place's name within the wire's bound, cut on a character boundary.
fn bounded(name: &str) -> String {
    if name.len() <= bounds::STRING {
        return name.to_owned();
    }
    let mut end = bounds::STRING;
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    name[..end].to_owned()
}

fn coordinates_name(latitude: f64, longitude: f64) -> String {
    format!("{latitude:.2}, {longitude:.2}")
}

fn valid_coordinates(latitude: f64, longitude: f64) -> bool {
    (-90.0..=90.0).contains(&latitude) && (-180.0..=180.0).contains(&longitude)
}

/// The Open-Meteo request for `place` in `units`.
pub fn forecast_url(place: &Place, units: TemperatureUnits) -> String {
    format!(
        "{FORECAST_URL}&latitude={:.4}&longitude={:.4}&temperature_unit={}",
        place.latitude,
        place.longitude,
        units_name(units)
    )
}

// ---------------------------------------------------------------------------------------------
// Answers
// ---------------------------------------------------------------------------------------------

#[derive(Deserialize)]
struct GeocodeAnswer {
    #[serde(default)]
    results: Vec<GeocodeResult>,
}

#[derive(Deserialize)]
struct GeocodeResult {
    name: String,
    latitude: f64,
    longitude: f64,
}

/// The first result of Open-Meteo's geocoding.
pub fn parse_geocode(body: &[u8]) -> Option<Place> {
    let answer: GeocodeAnswer = serde_json::from_slice(body).ok()?;
    let first = answer.results.into_iter().next()?;
    valid_coordinates(first.latitude, first.longitude).then(|| Place {
        name: bounded(&first.name),
        latitude: first.latitude,
        longitude: first.longitude,
    })
}

#[derive(Deserialize)]
struct IpAnswer {
    city: Option<String>,
    region: Option<String>,
    loc: Option<String>,
}

/// ipinfo.io's `{"city": "Stockholm", "loc": "59.3293,18.0686", …}`.
pub fn parse_ipinfo(body: &[u8]) -> Option<Place> {
    let answer: IpAnswer = serde_json::from_slice(body).ok()?;
    let (latitude, longitude) = answer.loc?.split_once(',').and_then(|(lat, lon)| {
        let lat: f64 = lat.trim().parse().ok()?;
        let lon: f64 = lon.trim().parse().ok()?;
        Some((lat, lon))
    })?;
    let name = [answer.city, answer.region]
        .into_iter()
        .flatten()
        .find(|name| !name.trim().is_empty())
        .unwrap_or_else(|| "Here".to_owned());
    valid_coordinates(latitude, longitude).then(|| Place {
        name: bounded(name.trim()),
        latitude,
        longitude,
    })
}

#[derive(Deserialize)]
struct ForecastAnswer {
    latitude: Option<f64>,
    longitude: Option<f64>,
    #[serde(default)]
    utc_offset_seconds: i64,
    current: Option<CurrentAnswer>,
    hourly: Option<HourlyAnswer>,
    daily: Option<DailyAnswer>,
}

#[derive(Deserialize)]
struct CurrentAnswer {
    time: String,
    temperature_2m: Option<f64>,
    relative_humidity_2m: Option<f64>,
    weather_code: Option<f64>,
    is_day: Option<f64>,
}

#[derive(Deserialize)]
struct HourlyAnswer {
    time: Vec<String>,
    #[serde(default)]
    temperature_2m: Vec<Option<f64>>,
    #[serde(default)]
    weather_code: Vec<Option<f64>>,
    #[serde(default)]
    is_day: Vec<Option<f64>>,
}

#[derive(Deserialize)]
struct DailyAnswer {
    #[serde(default)]
    temperature_2m_max: Vec<Option<f64>>,
    #[serde(default)]
    temperature_2m_min: Vec<Option<f64>>,
}

/// A WMO code as the proto carries it; `None` for what is not one (0…99).
fn wmo(code: Option<f64>) -> Option<u8> {
    code.filter(|code| code.is_finite() && (0.0..=99.0).contains(code))
        .map(|code| code.round() as u8)
}

fn temperature(value: Option<f64>) -> Option<f32> {
    value
        .filter(|value| value.is_finite() && value.abs() < 1000.0)
        .map(|value| value as f32)
}

/// Open-Meteo's forecast, and the coordinates it answered for. The answer's times are local
/// (`timezone=auto`), `YYYY-MM-DDTHH:MM`; `utc_offset_seconds` makes them Unix times. The hours
/// sent start at the current one; without an hourly day flag, 06:00–19:59 count as day (the
/// port's rule).
pub fn parse_forecast(body: &[u8]) -> Result<(Forecast, Option<(f64, f64)>), String> {
    let answer: ForecastAnswer =
        serde_json::from_slice(body).map_err(|err| format!("the forecast is not Open-Meteo's JSON ({err})"))?;
    let (Some(current), Some(hourly), Some(daily)) = (answer.current, answer.hourly, answer.daily) else {
        return Err("the forecast lacks its current, hourly or daily part".into());
    };
    let offset = answer.utc_offset_seconds;
    let now = Current {
        temperature: temperature(current.temperature_2m).ok_or("the forecast has no current temperature")?,
        humidity_percent: current
            .relative_humidity_2m
            .filter(|h| h.is_finite())
            .map_or(0, |h| h.clamp(0.0, 100.0).round() as u8),
        code: wmo(current.weather_code).ok_or("the forecast has no current weather code")?,
        is_day: current.is_day.is_none_or(|day| day != 0.0),
    };
    let this_hour = current
        .time
        .get(..13)
        .ok_or("the forecast's current time is malformed")?;
    let mut hours = Vec::with_capacity(HOURS);
    for (index, time) in hourly.time.iter().enumerate() {
        if hours.len() == HOURS {
            break;
        }
        if time.get(..13).is_none_or(|hour| hour < this_hour) {
            continue;
        }
        let (Some(unix_s), Some(temperature), Some(code)) = (
            local_unix(time, offset),
            temperature(hourly.temperature_2m.get(index).copied().flatten()),
            wmo(hourly.weather_code.get(index).copied().flatten()),
        ) else {
            continue;
        };
        let is_day = match hourly.is_day.get(index).copied().flatten() {
            Some(day) => day != 0.0,
            None => (6..20).contains(&((unix_s + offset).rem_euclid(86_400) / 3600)),
        };
        hours.push(Hour {
            unix_s,
            temperature,
            code,
            is_day,
        });
    }
    let answered = answer
        .latitude
        .zip(answer.longitude)
        .filter(|(lat, lon)| valid_coordinates(*lat, *lon));
    Ok((
        Forecast {
            current: now,
            today_max: temperature(daily.temperature_2m_max.first().copied().flatten()),
            today_min: temperature(daily.temperature_2m_min.first().copied().flatten()),
            hourly: hours,
        },
        answered,
    ))
}

/// `YYYY-MM-DDTHH:MM` at `offset` seconds east of UTC, as Unix time.
fn local_unix(time: &str, offset: i64) -> Option<i64> {
    let bytes = time.as_bytes();
    if bytes.len() < 16 || bytes[4] != b'-' || bytes[7] != b'-' || bytes[10] != b'T' || bytes[13] != b':' {
        return None;
    }
    let number = |range: std::ops::Range<usize>| -> Option<i64> {
        let text = time.get(range)?;
        text.bytes().all(|b| b.is_ascii_digit()).then(|| text.parse().ok())?
    };
    let (year, month, day) = (number(0..4)?, number(5..7)?, number(8..10)?);
    let (hour, minute) = (number(11..13)?, number(14..16)?);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 {
        return None;
    }
    Some(days_from_civil(year, month, day) * 86_400 + hour * 3600 + minute * 60 - offset)
}

/// Days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant's `days_from_civil`).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let day_of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::thread::JoinHandle;

    use skarn_panel_proto::BUILD_ID;
    use skarn_panel_proto::panel::{ImageSizes, PanelHelperConfig, ReqId, SkarnHello, ToHelper, ToSkarn};
    use skarn_panel_proto::testing::Peer;

    use super::super::http::tests::{FixtureServer, curl};
    use super::*;
    use crate::{BusAddresses, Environment, Exit, serve};

    /// The e2e suite's forecast (Stockholm, 2026-09-26 14:15 at UTC+2, rain).
    const FIXTURE: &[u8] = include_bytes!("../../../e2e/fixtures/open-meteo.json");

    fn fixture_url() -> String {
        format!("file://{}/../e2e/fixtures/open-meteo.json", env!("CARGO_MANIFEST_DIR"))
    }

    fn stockholm() -> WeatherSettings {
        WeatherSettings {
            place: Some("Stockholm".into()),
            coordinates: Some((59.33, 18.07)),
            units: TemperatureUnits::Celsius,
            refresh_minutes: 15,
            ip_location: true,
        }
    }

    fn named(place: &str) -> WeatherSettings {
        WeatherSettings {
            place: Some(place.into()),
            coordinates: None,
            ..stockholm()
        }
    }

    fn config(root: &Path, weather: Option<WeatherSettings>) -> PanelHelperConfig {
        PanelHelperConfig {
            favourites_file: root.join("favourites.json"),
            calculator: Default::default(),
            currency_rates: false,
            weather,
            notifications: None,
            clipboard: None,
            wallpaper_folder: root.join("wallpapers"),
            tray: false,
            gpu: Default::default(),
            sandbox: false,
            icon_theme: "breeze".into(),
            lock_on_sleep: false,
            lock_on_logind_request: false,
            network: None,
            bluetooth: None,
        }
    }

    fn dirs(root: &Path) -> Dirs {
        Dirs {
            state_root: root.join("state/skarn"),
            state: root.join("state/skarn/panel"),
            cache_root: root.join("cache/skarn"),
            cache: root.join("cache/skarn/panel"),
            thumbnails: root.join("cache/thumbnails"),
            qalculate: root.join("data/qalculate"),
        }
    }

    /// A helper core serving only the weather, and the fake Skarn's end of its link. No bus is
    /// named: nothing here can reach a bus of the user's.
    struct Helper {
        peer: Peer,
        thread: Option<JoinHandle<Exit>>,
        statuses: Vec<ServiceState>,
        replies: Vec<(ReqId, Result<Answer, Failure>)>,
    }

    impl Helper {
        fn start(root: &Path, seams: Seams, weather: Option<WeatherSettings>) -> Helper {
            let (mut peer, theirs) = Peer::pair().unwrap();
            peer.set_timeout(Duration::from_secs(30));
            let env = Environment {
                seams: seams.into(),
                dirs: dirs(root).into(),
                buses: BusAddresses::default(),
            };
            let hello = SkarnHello {
                build: BUILD_ID,
                skarn_pid: std::process::id(),
                config: config(root, weather),
                sizes: ImageSizes::default(),
                held_images: Vec::new(),
                locked: false,
                watch: WatchSet::empty(),
            };
            let specs = vec![super::super::ServiceSpec::new(
                Service::Weather,
                Some(Domain::Weather),
                run,
            )];
            let thread = std::thread::spawn(move || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(serve(theirs, hello, env, specs, std::future::pending()))
            });
            Helper {
                peer,
                thread: Some(thread),
                statuses: Vec::new(),
                replies: Vec::new(),
            }
        }

        /// The next message about the weather: its object, or `None` for an emptied domain.
        /// Statuses and replies on the way are kept.
        fn next(&mut self) -> Option<Weather> {
            loop {
                match self.peer.recv::<ToSkarn>().expect("a message from the helper").0 {
                    ToSkarn::Upsert(Object::Weather(weather)) => return Some(weather),
                    // The service only ever snapshots the domain empty.
                    ToSkarn::Snapshot {
                        domain: Domain::Weather,
                    } => return None,
                    ToSkarn::Status {
                        service: Service::Weather,
                        state,
                    } => self.statuses.push(state),
                    ToSkarn::Reply { req, result } => self.replies.push((req, result)),
                    _ => {}
                }
            }
        }

        /// The next weather that is not `Loading`.
        fn settled(&mut self) -> Weather {
            loop {
                if let Some(weather) = self.next().filter(|weather| weather.state != WeatherState::Loading) {
                    return weather;
                }
            }
        }

        /// The next weather that `wanted` accepts.
        fn until(&mut self, wanted: impl Fn(&Weather) -> bool) -> Weather {
            loop {
                let weather = self.settled();
                if wanted(&weather) {
                    return weather;
                }
            }
        }

        /// The reply to the only request sent.
        fn reply(&mut self) -> (ReqId, Result<Answer, Failure>) {
            while self.replies.is_empty() {
                if let (ToSkarn::Reply { req, result }, _) = self.peer.recv::<ToSkarn>().expect("a reply") {
                    self.replies.push((req, result));
                }
            }
            self.replies.remove(0)
        }

        fn send(&self, msg: ToHelper) {
            self.peer.send(&msg, Vec::new()).unwrap();
        }

        /// Ends the helper, which writes the state files first.
        fn stop(mut self) {
            self.send(ToHelper::Shutdown);
            assert_eq!(self.thread.take().unwrap().join().unwrap(), Exit::Normal);
        }
    }

    fn fixture_seams() -> Seams {
        Seams {
            weather_url: Some(fixture_url()),
            ..Seams::default()
        }
    }

    /// Writes the fixture's forecast for Stockholm as `weather.json`, fetched `age_s` ago.
    fn cached(root: &Path, age_s: i64) {
        let (forecast, _) = parse_forecast(FIXTURE).unwrap();
        let file = ForecastFile {
            fetched_unix_s: now_unix() - age_s,
            units: "celsius".into(),
            place: Place {
                name: "Stockholm".into(),
                latitude: 59.33,
                longitude: 18.07,
            },
            forecast,
        };
        crate::persist::save_json(&dirs(root).state.join(FORECAST_FILE), &file).unwrap();
    }

    fn unavailable(state: Option<&ServiceState>) -> Option<Unavailable> {
        match state? {
            ServiceState::Unavailable { reason, .. } => Some(*reason),
            _ => None,
        }
    }

    #[test]
    fn the_fixture_parses_into_the_next_24_hours() {
        let (forecast, answered) = parse_forecast(FIXTURE).unwrap();
        assert_eq!(answered, Some((59.33, 18.07)));
        assert_eq!(
            forecast.current,
            Current {
                temperature: 12.4,
                humidity_percent: 81,
                code: 63,
                is_day: true
            }
        );
        assert_eq!((forecast.today_max, forecast.today_min), (Some(15.2), Some(8.6)));
        assert_eq!(forecast.hourly.len(), HOURS);
        // 14:00 at UTC+2, the answer's current hour.
        assert_eq!(forecast.hourly[0].unix_s, 1_790_424_000);
        assert_eq!(forecast.hourly[0].temperature, 14.8);
        assert_eq!(forecast.hourly[0].code, 63);
        assert!(forecast.hourly[0].is_day);
        assert!(forecast.hourly.windows(2).all(|w| w[1].unix_s - w[0].unix_s == 3600));
        // 20:00 local: night by the port's rule, the fixture having no hourly day flag.
        assert!(!forecast.hourly[6].is_day);
        assert!(forecast.hourly[16].is_day, "06:00 the next day");
    }

    #[test]
    fn broken_answers_are_refused() {
        assert!(parse_forecast(b"<html>").is_err());
        assert!(parse_forecast(b"{}").is_err());
        let no_temperature = br#"{"current": {"time": "2026-01-01T00:00", "weather_code": 1},
            "hourly": {"time": []}, "daily": {}}"#;
        assert!(parse_forecast(no_temperature).is_err());
        let minimal = br#"{"current": {"time": "2026-01-01T00:00", "temperature_2m": -3,
            "weather_code": 71.0}, "hourly": {"time": ["2026-01-01T00:00", "bad"],
            "temperature_2m": [-3, 1], "weather_code": [71, 3], "is_day": [0, 1]}, "daily": {}}"#;
        let (forecast, answered) = parse_forecast(minimal).unwrap();
        assert_eq!(answered, None);
        assert_eq!(forecast.current.humidity_percent, 0);
        assert!(forecast.current.is_day);
        assert_eq!(forecast.hourly.len(), 1, "the malformed hour is skipped");
        assert!(!forecast.hourly[0].is_day);
        assert_eq!(forecast.today_max, None);
    }

    #[test]
    fn local_times_become_unix_times() {
        assert_eq!(local_unix("1970-01-01T00:00", 0), Some(0));
        assert_eq!(local_unix("2000-03-01T00:00", 0), Some(951_868_800));
        assert_eq!(local_unix("2026-09-26T14:00", 7200), Some(1_790_424_000));
        assert_eq!(local_unix("2026-09-26T14:00", -3600), Some(1_790_424_000 + 3 * 3600));
        for bad in [
            "2026-09-26",
            "2026-13-01T00:00",
            "2026-09-26T24:00",
            "x026-09-26T14:00",
            "2026-09-26 14:00",
        ] {
            assert_eq!(local_unix(bad, 0), None, "{bad}");
        }
    }

    #[test]
    fn lookups_parse_their_answers() {
        let geocode = br#"{"results": [{"name": "Gothenburg", "latitude": 57.70716, "longitude": 11.96679}]}"#;
        assert_eq!(
            parse_geocode(geocode),
            Some(Place {
                name: "Gothenburg".into(),
                latitude: 57.70716,
                longitude: 11.96679
            })
        );
        assert_eq!(parse_geocode(br#"{"generationtime_ms": 1}"#), None);
        assert_eq!(
            parse_geocode(br#"{"results": [{"name": "x", "latitude": 91, "longitude": 0}]}"#),
            None
        );
        let ip = br#"{"ip": "192.0.2.1", "city": "Uppsala", "loc": "59.8586,17.6389"}"#;
        assert_eq!(parse_ipinfo(ip).unwrap().name, "Uppsala");
        assert_eq!(
            parse_ipinfo(br#"{"region": "Uppland", "loc": "59.8,17.6"}"#)
                .unwrap()
                .name,
            "Uppland"
        );
        assert_eq!(parse_ipinfo(br#"{"loc": "59.8,17.6"}"#).unwrap().name, "Here");
        assert_eq!(parse_ipinfo(br#"{"city": "x", "loc": "nowhere"}"#), None);
        assert_eq!(parse_ipinfo(br#"{"bogon": true}"#), None);
    }

    #[test]
    fn the_forecast_url_carries_the_place_and_units() {
        let place = Place {
            name: "x".into(),
            latitude: 59.33,
            longitude: -18.07,
        };
        let url = forecast_url(&place, TemperatureUnits::Fahrenheit);
        assert!(url.starts_with("https://api.open-meteo.com/v1/forecast?"), "{url}");
        assert!(url.contains("&latitude=59.3300&longitude=-18.0700"), "{url}");
        assert!(url.ends_with("&temperature_unit=fahrenheit"), "{url}");
        assert!(url.contains("current=temperature_2m,relative_humidity_2m,weather_code,is_day&"));
    }

    #[test]
    fn a_fixture_forecast_is_sent_and_kept() {
        if curl().is_none() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let mut helper = Helper::start(root.path(), fixture_seams(), Some(stockholm()));
        let weather = helper.settled();
        assert_eq!(weather.state, WeatherState::Ok);
        assert_eq!(weather.place, "Stockholm");
        assert_eq!(weather.units, TemperatureUnits::Celsius);
        assert_eq!(weather.current.unwrap().temperature, 12.4);
        assert_eq!((weather.today_max, weather.today_min), (Some(15.2), Some(8.6)));
        assert_eq!(weather.hourly.len(), HOURS);
        assert!(!weather.stale);
        assert!(weather.fetched_unix_s.is_some_and(|at| (now_unix() - at).abs() < 60));
        assert_eq!(helper.statuses.last(), Some(&ServiceState::Ready));
        helper.stop();

        let kept: ForecastFile = load(dirs(root.path()).state.join(FORECAST_FILE)).expect("weather.json");
        assert_eq!(kept.units, "celsius");
        assert_eq!(kept.place.name, "Stockholm");
        assert_eq!(kept.forecast.current.code, 63);
    }

    #[test]
    fn a_failed_fetch_sends_the_cache_as_stale() {
        if curl().is_none() {
            return;
        }
        let server = FixtureServer::start(500, b"down".to_vec());
        let seams = Seams {
            weather_url: Some(server.url("/forecast")),
            ..Seams::default()
        };
        let root = tempfile::tempdir().unwrap();

        // Fresh enough: shown as it is, nothing fetched.
        cached(root.path(), 60);
        let mut helper = Helper::start(root.path(), seams.clone(), Some(stockholm()));
        let weather = helper.settled();
        assert_eq!((weather.state, weather.stale), (WeatherState::Ok, false));
        helper.stop();
        assert_eq!(server.hits(), 0);

        // Older than refresh_minutes: fetched, failed, and the cache sent again as stale.
        cached(root.path(), 3600);
        let mut helper = Helper::start(root.path(), seams.clone(), Some(stockholm()));
        let weather = helper.until(|weather| weather.stale);
        assert_eq!(weather.state, WeatherState::Ok);
        assert_eq!(weather.current.unwrap().temperature, 12.4);
        helper.stop();
        assert_eq!(server.hits(), 1);

        // Without a cache: Failed.
        std::fs::remove_file(dirs(root.path()).state.join(FORECAST_FILE)).unwrap();
        let mut helper = Helper::start(root.path(), seams, Some(stockholm()));
        assert_eq!(helper.settled().state, WeatherState::Failed);
        helper.stop();
    }

    #[test]
    fn offline_reads_nothing_but_files() {
        if curl().is_none() {
            return;
        }
        let offline = Seams {
            offline: true,
            ..Seams::default()
        };
        let root = tempfile::tempdir().unwrap();
        let mut helper = Helper::start(root.path(), offline.clone(), Some(stockholm()));
        assert_eq!(helper.settled().state, WeatherState::Failed);
        assert_eq!(unavailable(helper.statuses.last()), Some(Unavailable::Offline));
        helper.stop();

        cached(root.path(), 3600);
        let mut helper = Helper::start(root.path(), offline, Some(stockholm()));
        let weather = helper.until(|weather| weather.stale);
        assert_eq!(weather.state, WeatherState::Ok);
        helper.stop();

        // The e2e configuration: offline, and the forecast from a file.
        let root = tempfile::tempdir().unwrap();
        let seams = Seams {
            offline: true,
            ..fixture_seams()
        };
        let mut helper = Helper::start(root.path(), seams, Some(stockholm()));
        let weather = helper.settled();
        assert_eq!((weather.state, weather.stale), (WeatherState::Ok, false));
        helper.stop();
    }

    #[test]
    fn a_place_name_is_geocoded_once() {
        if curl().is_none() {
            return;
        }
        let server = FixtureServer::start(
            200,
            br#"{"results": [{"name": "Gothenburg", "latitude": 57.70716, "longitude": 11.96679}]}"#.to_vec(),
        );
        let seams = Seams {
            geocode_url: Some(server.url("/search")),
            ..fixture_seams()
        };
        let root = tempfile::tempdir().unwrap();
        let mut helper = Helper::start(root.path(), seams.clone(), Some(named("Göteborg")));
        let weather = helper.settled();
        assert_eq!(
            (weather.state, weather.place.as_str()),
            (WeatherState::Ok, "Gothenburg")
        );
        helper.stop();
        assert_eq!(server.hits(), 1);
        let kept: PlaceFile = load(dirs(root.path()).state.join(PLACE_FILE)).expect("weather-place.json");
        assert_eq!((kept.query.as_str(), kept.source.as_str()), ("Göteborg", "geocode"));

        // The kept place answers the same question at the next start; another name is asked.
        let mut helper = Helper::start(root.path(), seams, Some(named("Göteborg")));
        assert_eq!(helper.settled().place, "Gothenburg");
        assert_eq!(server.hits(), 1);
        helper.send(ToHelper::Config(config(root.path(), Some(named("Malmö")))));
        helper.until(|weather| weather.state == WeatherState::Ok);
        helper.stop();
        assert_eq!(server.hits(), 2);
    }

    #[test]
    fn the_ip_lookup_names_the_place() {
        if curl().is_none() {
            return;
        }
        let server = FixtureServer::start(200, br#"{"city": "Uppsala", "loc": "59.8586,17.6389"}"#.to_vec());
        let seams = Seams {
            geo_url: Some(server.url("/json")),
            ..fixture_seams()
        };
        let ip = WeatherSettings {
            place: None,
            coordinates: None,
            ..stockholm()
        };
        let root = tempfile::tempdir().unwrap();
        let mut helper = Helper::start(root.path(), seams, Some(ip.clone()));
        assert_eq!(helper.settled().place, "Uppsala");
        helper.stop();
        assert_eq!(server.hits(), 1);

        // With a forecast fixture and no lookup URL, nothing asks where the machine is: the
        // answer's coordinates name the place.
        let root = tempfile::tempdir().unwrap();
        let mut helper = Helper::start(root.path(), fixture_seams(), Some(ip));
        let weather = helper.settled();
        assert_eq!(
            (weather.state, weather.place.as_str()),
            (WeatherState::Ok, "59.33, 18.07")
        );
        helper.stop();
    }

    #[test]
    fn no_place_without_a_setting_or_the_ip_lookup() {
        let root = tempfile::tempdir().unwrap();
        let nowhere = WeatherSettings {
            place: None,
            coordinates: None,
            ip_location: false,
            ..stockholm()
        };
        let mut helper = Helper::start(root.path(), Seams::default(), Some(nowhere));
        assert_eq!(helper.settled().state, WeatherState::NoPlace);
        assert_eq!(unavailable(helper.statuses.last()), Some(Unavailable::NoPlace));
        helper.stop();
    }

    #[test]
    fn switched_off_it_sends_nothing_and_refuses_refreshes() {
        let root = tempfile::tempdir().unwrap();
        let mut helper = Helper::start(root.path(), Seams::default(), None);
        assert_eq!(helper.next(), None, "an empty snapshot");
        assert_eq!(helper.statuses, [ServiceState::Disabled]);
        helper.send(ToHelper::Request {
            req: ReqId(9),
            body: Req::WeatherRefresh,
        });
        assert_eq!(helper.reply(), (ReqId(9), Err(Failure::Unavailable(Service::Weather))));
        helper.stop();
    }

    #[test]
    fn new_units_fetch_again_and_refreshes_are_patient() {
        if curl().is_none() {
            return;
        }
        let server = FixtureServer::start(200, FIXTURE.to_vec());
        let seams = Seams {
            weather_url: Some(server.url("/forecast")),
            ..Seams::default()
        };
        let root = tempfile::tempdir().unwrap();
        let mut helper = Helper::start(root.path(), seams, Some(stockholm()));
        assert_eq!(helper.settled().units, TemperatureUnits::Celsius);
        assert_eq!(server.hits(), 1);

        let fahrenheit = WeatherSettings {
            units: TemperatureUnits::Fahrenheit,
            ..stockholm()
        };
        helper.send(ToHelper::Config(config(root.path(), Some(fahrenheit))));
        let weather = helper.until(|weather| weather.state == WeatherState::Ok);
        assert_eq!(weather.units, TemperatureUnits::Fahrenheit);
        assert_eq!(server.hits(), 2);

        // Within REFRESH_PATIENCE of the last fetch: answered, nothing fetched.
        helper.send(ToHelper::Request {
            req: ReqId(1),
            body: Req::WeatherRefresh,
        });
        assert_eq!(helper.reply(), (ReqId(1), Ok(Answer::Ok)));
        helper.stop();
        assert_eq!(server.hits(), 2);
    }
}
