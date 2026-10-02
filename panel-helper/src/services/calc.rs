//! The calculator (01 §6.3.8, §7.3.8): the launcher's answer row. Skarn debounces the query and
//! sends `Calc { generation, query }`; this service decides whether the query is a calculation at
//! all, asks `qalc` or the built-in engine, and answers `Answer::Calc(None)` for anything that is
//! not one, so that Skarn shows no row.
//!
//! **The classifier** ([`classify`], pure) keeps the launcher's ordinary searches away from the
//! engines: `firefox` or `gtk-3 demo` must never become a formula. A query is a calculation when it
//! starts with `=`, or holds a number and either `to`/`in` between two terms, or an operator, a
//! function, a unit or a currency, and no word the calculator does not know. A unit or currency
//! word counts after a number or after `to`/`in` (`10 eur to sek`, not `php 8`). A conversion
//! written with ` in ` is sent with ` to `: `qalc` reads `in` as inches ([HS §12]).
//!
//! **qalc** (`calculator = "auto"` when it is installed, or `"qalc"`): `qalc -t -m 2000 -- <query>`,
//! killed after [`QALC_PATIENCE`], with `LC_NUMERIC=C.UTF-8` (and no `LC_ALL`) so that its answer
//! has a decimal point whatever the user's locale (ARC-17, D-R5). When the user's numeric locale
//! writes a decimal comma, a comma between two digits of the query becomes a point first, so
//! `1,5 + 1` still means 2.5. An answer equal to the query (qalc's "nothing to do") is `None`.
//!
//! **fend-core** (`"builtin"`, or `"auto"` without qalc or when qalc failed): in process on the
//! blocking pool, stopped after [`FEND_BUDGET`]. Currencies come from the ECB's daily reference
//! rates, kept as `rates.xml` in the state directory (contract A17) and fetched once a day.
//! qalc keeps its own rates: once a day `qalc -e -t 1` refreshes them under
//! `$XDG_DATA_HOME/qalculate`, the one directory outside Skarn's that the sandbox lets it write.
//!
//! **A newer query cancels the older one**: its `qalc` is killed (or fend interrupted) and its
//! request answered `Gone`; Skarn drops answers of old generations anyway.
//!
//! **Seams** (contract §1.7): `SKARN_PANEL_QALC` names the binary, or `none`; with
//! `SKARN_PANEL_OFFLINE=1` no rates are fetched; `SKARN_PANEL_RATES_URL` replaces the ECB's URL,
//! and while any fixture URL is set without it, no rates are fetched and `qalc -e` never runs — a
//! test never asks the network.
//!
//! Queries are never logged: what a user calculates is theirs.

use std::collections::HashMap;
use std::ffi::{CStr, CString, OsString};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use skarn_panel_proto::common::{Unavailable, bounds};
use skarn_panel_proto::panel::{
    Answer, CalcEngine, CalcKind, CalcMode, CalcResult, Failure, PanelHelperConfig, Req, Service, ServiceState,
};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use super::http::Http;
use super::{Responder, ServiceCx, ServiceSpec};
use crate::{Qalc, Seams};

/// How long a `qalc` answer may take before the process is killed (01 §7.3.8): within Skarn's
/// 3 s deadline for a `Calc`.
pub const QALC_PATIENCE: Duration = Duration::from_millis(2500);

/// qalc's own limit for the calculation and its display (`-m`), in milliseconds: it gives up a
/// little before it is killed, so a huge power ends with an answer rather than a kill.
const QALC_TIME_LIMIT_MS: &str = "2000";

/// The most of qalc's output read; an answer longer than the wire's string bound is dropped anyway.
const QALC_OUTPUT_CAP: u64 = 64 * 1024;

/// The built-in engine's budget per query (01 §7.3.8).
pub const FEND_BUDGET: Duration = Duration::from_secs(1);

/// How often the rates are refreshed: the ECB publishes once a working day.
pub const RATES_EVERY: Duration = Duration::from_secs(24 * 60 * 60);

/// The wait after a failed refresh of the rates.
pub const RATES_RETRY: Duration = Duration::from_secs(60 * 60);

/// The largest rates file read (the ECB's is some 2 KiB).
pub const RATES_CAP: usize = 256 * 1024;

/// How long `qalc -e` may take to fetch its rates.
const QALC_UPDATE_PATIENCE: Duration = Duration::from_secs(60);

/// The ECB's rates, in the state directory (contract A17).
pub const RATES_FILE: &str = "rates.xml";

/// The ECB's daily euro reference rates.
const ECB_URL: &str = "https://www.ecb.europa.eu/stats/eurofxref/eurofxref-daily.xml";

/// The calculator's registry entry. It publishes no domain: its answers are replies.
pub fn spec() -> ServiceSpec {
    ServiceSpec::new(Service::Calc, None, run)
}

// ---------------------------------------------------------------------------------------------
// The service
// ---------------------------------------------------------------------------------------------

/// The rates fend converts currencies with, shared by the service, its jobs and the task keeping
/// them fresh.
type SharedRates = Arc<Mutex<Option<Arc<Rates>>>>;

/// What the configuration asks of the calculator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Settings {
    mode: CalcMode,
    currency_rates: bool,
}

impl Settings {
    fn of(config: &PanelHelperConfig) -> Settings {
        Settings {
            mode: config.calculator,
            currency_rates: config.currency_rates,
        }
    }
}

/// Which engine answers, for a mode and whether qalc is installed.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Engine {
    /// No calculator: every query is `None`.
    Off,
    /// qalc, and fend when qalc fails (`auto`), or qalc alone (`qalc`).
    Qalc {
        path: PathBuf,
        fallback: bool,
    },
    Fend,
}

impl Engine {
    fn choose(mode: CalcMode, qalc: Option<&Path>) -> Engine {
        match (mode, qalc) {
            (CalcMode::Off, _) | (CalcMode::Qalc, None) => Engine::Off,
            (CalcMode::Builtin, _) | (CalcMode::Auto, None) => Engine::Fend,
            (CalcMode::Auto, Some(path)) => Engine::Qalc {
                path: path.to_owned(),
                fallback: true,
            },
            (CalcMode::Qalc, Some(path)) => Engine::Qalc {
                path: path.to_owned(),
                fallback: false,
            },
        }
    }
}

/// The state a mode means: `qalc` without qalc is unavailable, not a silent built-in engine.
fn state(mode: CalcMode, qalc: Option<&Path>) -> ServiceState {
    match (mode, qalc) {
        (CalcMode::Off, _) => ServiceState::Disabled,
        (CalcMode::Qalc, None) => ServiceState::Unavailable {
            reason: Unavailable::NotInstalled,
            detail: "qalc is not installed".into(),
        },
        _ => ServiceState::Ready,
    }
}

struct CalcService {
    cx: ServiceCx,
    qalc: Option<PathBuf>,
    decimal_comma: bool,
    rates: SharedRates,
    settings: Option<Settings>,
    keeper: Option<JoinHandle<()>>,
    /// Cancels the query being answered.
    current: Option<oneshot::Sender<()>>,
}

impl Drop for CalcService {
    fn drop(&mut self) {
        if let Some(keeper) = self.keeper.take() {
            keeper.abort();
        }
    }
}

/// The service: runs until the helper ends.
async fn run(cx: ServiceCx) {
    let mut config = cx.config.clone();
    let settings = Settings::of(&config.borrow_and_update());
    let file = cx.dirs.state.join(RATES_FILE);
    let kept = tokio::task::spawn_blocking(move || load_rates(&file))
        .await
        .ok()
        .flatten();
    let mut service = CalcService {
        qalc: find_qalc(&cx.seams, std::env::var_os("PATH")),
        decimal_comma: user_decimal_comma(),
        rates: Arc::new(Mutex::new(kept.map(Arc::new))),
        settings: None,
        keeper: None,
        current: None,
        cx,
    };
    service.configure(settings);
    loop {
        tokio::select! {
            changed = config.changed() => {
                if changed.is_err() {
                    return;
                }
                let settings = Settings::of(&config.borrow_and_update());
                service.configure(settings);
            }
            request = service.cx.next_request() => {
                let Some(request) = request else { return };
                // A `Config` Skarn sent before this request applies to it, whichever branch
                // `select!` polled first.
                let settings = Settings::of(&config.borrow_and_update());
                service.configure(settings);
                match request.body {
                    Req::Calc { query, .. } => service.answer(query, request.reply),
                    other => {
                        request.reply.send(Err(Failure::Invalid(format!("not a calculator request: {other:?}"))));
                    }
                }
            }
        }
    }
}

impl CalcService {
    /// Applies `[panel.launcher] calculator` and `currency_rates` (the `Hello`'s, then each
    /// reload's): the state, and the task that keeps the rates fresh.
    fn configure(&mut self, settings: Settings) {
        if self.settings == Some(settings) {
            return;
        }
        self.settings = Some(settings);
        self.cx.status(state(settings.mode, self.qalc.as_deref()));
        if let Some(keeper) = self.keeper.take() {
            keeper.abort();
        }
        let engine = Engine::choose(settings.mode, self.qalc.as_deref());
        if let Some(keeper) = Keeper::plan(&engine, settings.currency_rates, &self.cx) {
            self.keeper = Some(tokio::spawn(keeper.run(self.rates.clone())));
        }
    }

    /// Starts answering `query`, cancelling the query before it.
    fn answer(&mut self, query: String, reply: Responder) {
        if let Some(cancel) = self.current.take() {
            let _ = cancel.send(());
        }
        let settings = self.settings.expect("configured before the first request");
        let engine = Engine::choose(settings.mode, self.qalc.as_deref());
        let rates = self.rates.lock().ok().and_then(|rates| rates.clone());
        let decimal_comma = self.decimal_comma;
        let (cancel, cancelled) = oneshot::channel();
        self.current = Some(cancel);
        tokio::spawn(async move {
            tokio::select! {
                // Dropping the evaluation kills its qalc and interrupts fend.
                result = evaluate(engine, &query, decimal_comma, rates) => {
                    reply.send(Ok(Answer::Calc(result)));
                }
                _ = cancelled => reply.send(Err(Failure::Gone)),
            }
        });
    }
}

/// The answer to `query` from `engine`; `None` when it is not a calculation or no engine answers.
async fn evaluate(engine: Engine, query: &str, decimal_comma: bool, rates: Option<Arc<Rates>>) -> Option<CalcResult> {
    if engine == Engine::Off {
        return None;
    }
    let calculation = classify(query)?;
    let query = if decimal_comma {
        points_for_commas(&calculation.query)
    } else {
        calculation.query
    };
    let kind = calculation.kind;
    match engine {
        Engine::Off => None,
        Engine::Qalc { path, fallback } => match run_qalc(&path, &query, &[]).await {
            QalcOutcome::Answer(answer) => shape(&answer, kind, CalcEngine::Qalc),
            // qalc understood it and had nothing to add, or ran out of time: fend would do no
            // better, and Skarn's deadline is near.
            QalcOutcome::Unchanged | QalcOutcome::TimedOut => None,
            QalcOutcome::Failed(why) => {
                tracing::debug!("calculator: qalc failed ({why})");
                if fallback {
                    fend_async(query, rates, kind).await
                } else {
                    None
                }
            }
        },
        Engine::Fend => fend_async(query, rates, kind).await,
    }
}

/// The answer as the launcher shows and copies it: `= 11` for arithmetic, `110.15 SEK` for a
/// conversion; qalc's minus sign (U+2212) is copied as `-`. `None` when there is nothing to show
/// or it would not fit the wire.
fn shape(answer: &str, kind: CalcKind, engine: CalcEngine) -> Option<CalcResult> {
    let answer = answer.trim();
    if answer.is_empty() || answer.contains('\n') {
        return None;
    }
    let display = match kind {
        CalcKind::Math => format!("= {answer}"),
        CalcKind::Conversion | CalcKind::Currency => answer.to_owned(),
    };
    let copy = answer.replace('\u{2212}', "-");
    (display.len() <= bounds::STRING && copy.len() <= bounds::STRING).then_some(CalcResult {
        display,
        copy,
        kind,
        engine,
    })
}

// ---------------------------------------------------------------------------------------------
// The classifier
// ---------------------------------------------------------------------------------------------

/// A query the classifier took for a calculation: what to send, and what kind it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Calculation {
    pub query: String,
    pub kind: CalcKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Token<'a> {
    Number,
    Word(&'a str),
    Symbol(char),
}

/// The query's tokens with their byte ranges: numbers (with `.` or `,` between digits), words
/// (letters, or `°` and letters) and single symbols; whitespace separates.
fn tokens(text: &str) -> Vec<(Token<'_>, std::ops::Range<usize>)> {
    let mut tokens = Vec::new();
    let mut chars = text.char_indices().peekable();
    while let Some((start, c)) = chars.next() {
        if c.is_whitespace() {
            continue;
        }
        let mut end = start + c.len_utf8();
        let token = if c.is_ascii_digit() {
            while let Some(&(at, next)) = chars.peek() {
                let separator = matches!(next, '.' | ',')
                    && text[at + 1..]
                        .chars()
                        .next()
                        .is_some_and(|after| after.is_ascii_digit());
                if next.is_ascii_digit() || separator {
                    end = at + next.len_utf8();
                    chars.next();
                } else {
                    break;
                }
            }
            Token::Number
        } else if c.is_alphabetic() || (c == '°' && chars.peek().is_some_and(|&(_, next)| next.is_alphabetic())) {
            while let Some(&(at, next)) = chars.peek() {
                if next.is_alphabetic() {
                    end = at + next.len_utf8();
                    chars.next();
                } else {
                    break;
                }
            }
            Token::Word(&text[start..end])
        } else {
            Token::Symbol(c)
        };
        tokens.push((token, start..end));
    }
    tokens
}

/// Operators, and the brackets of a function's argument.
const OPERATORS: &[char] = &[
    '+', '-', '*', '/', '^', '%', '!', '(', ')', '×', '÷', '·', '−', '√', '<', '>', '=',
];

const CURRENCY_SYMBOLS: &[char] = &['$', '€', '£', '¥', '₹', '₽', '₩', '₺'];

/// Functions and constants: a number with one of these is arithmetic (`sqrt 2`, `2 pi`).
const FUNCTIONS: &[&str] = &[
    "sqrt", "cbrt", "root", "sin", "cos", "tan", "asin", "acos", "atan", "sinh", "cosh", "tanh", "ln", "log", "exp",
    "abs", "round", "floor", "ceil", "trunc", "min", "max", "mod", "rem", "pi", "tau", "e", "i", "x",
];

/// Words that belong in a calculation without making one.
const LINKING: &[&str] = &["to", "in", "into", "as", "of", "per", "and", "plus", "minus", "times"];

/// The currencies of the ECB's reference rates, lower case.
const ISO_CURRENCIES: &[&str] = &[
    "eur", "usd", "jpy", "bgn", "czk", "dkk", "gbp", "huf", "pln", "ron", "sek", "chf", "isk", "nok", "try", "aud",
    "brl", "cad", "cny", "hkd", "idr", "ils", "inr", "krw", "mxn", "myr", "nzd", "php", "sgd", "thb", "zar",
];

/// Currency names and abbreviations.
const CURRENCY_NAMES: &[&str] = &[
    "btc", "euro", "euros", "dollar", "dollars", "cent", "cents", "yen", "yuan", "krona", "kronor", "krone", "kroner",
    "kr", "franc", "francs", "rupee", "rupees", "ruble", "rubles", "rouble", "roubles", "peso", "pesos", "zloty",
    "lira", "forint", "won", "rand", "baht",
];

/// Units, lower case: length, mass, volume, time, temperature, data, speed, energy, power,
/// pressure, angles, area, frequency, electricity.
const UNITS: &[&str] = &[
    "m",
    "km",
    "cm",
    "mm",
    "um",
    "µm",
    "nm",
    "mi",
    "mile",
    "miles",
    "yd",
    "yard",
    "yards",
    "ft",
    "feet",
    "foot",
    "in",
    "inch",
    "inches",
    "nmi",
    "au",
    "ly",
    "lightyear",
    "lightyears",
    "meter",
    "meters",
    "metre",
    "metres",
    "g",
    "kg",
    "mg",
    "t",
    "ton",
    "tons",
    "tonne",
    "tonnes",
    "lb",
    "lbs",
    "pound",
    "pounds",
    "oz",
    "ounce",
    "ounces",
    "st",
    "stone",
    "gram",
    "grams",
    "kilogram",
    "kilograms",
    "l",
    "ml",
    "cl",
    "dl",
    "liter",
    "liters",
    "litre",
    "litres",
    "gal",
    "gallon",
    "gallons",
    "cup",
    "cups",
    "tbsp",
    "tsp",
    "floz",
    "pint",
    "pints",
    "quart",
    "quarts",
    "s",
    "sec",
    "secs",
    "second",
    "seconds",
    "ms",
    "min",
    "mins",
    "minute",
    "minutes",
    "h",
    "hr",
    "hrs",
    "hour",
    "hours",
    "d",
    "day",
    "days",
    "week",
    "weeks",
    "wk",
    "month",
    "months",
    "year",
    "years",
    "yr",
    "c",
    "f",
    "k",
    "celsius",
    "fahrenheit",
    "kelvin",
    "°c",
    "°f",
    "degc",
    "degf",
    "b",
    "kb",
    "mb",
    "gb",
    "tb",
    "pb",
    "kib",
    "mib",
    "gib",
    "tib",
    "bit",
    "bits",
    "byte",
    "bytes",
    "kbit",
    "mbit",
    "gbit",
    "mph",
    "kph",
    "kmh",
    "knot",
    "knots",
    "kn",
    "j",
    "kj",
    "mj",
    "cal",
    "kcal",
    "wh",
    "kwh",
    "mwh",
    "w",
    "kw",
    "mw",
    "gw",
    "hp",
    "ev",
    "pa",
    "kpa",
    "hpa",
    "bar",
    "mbar",
    "psi",
    "atm",
    "deg",
    "degree",
    "degrees",
    "rad",
    "radian",
    "radians",
    "ha",
    "hectare",
    "hectares",
    "acre",
    "acres",
    "sqm",
    "sqft",
    "hz",
    "khz",
    "mhz",
    "ghz",
    "v",
    "mv",
    "kv",
    "a",
    "ma",
    "ohm",
    "ohms",
    "n",
];

/// Whether `query` is a calculation (01 §7.3.8), and the form it is sent in.
pub fn classify(query: &str) -> Option<Calculation> {
    let text = query.trim();
    let (forced, text) = match text.strip_prefix('=') {
        Some(rest) => (true, rest.trim()),
        None => (false, text),
    };
    if text.is_empty() {
        return None;
    }
    let tokens = tokens(text);
    let (mut number, mut operator, mut unit, mut currency, mut unknown) = (false, false, false, false, false);
    // The ` to `/` in ` between two terms, and whether any of them is a ` to `.
    let mut links: Vec<std::ops::Range<usize>> = Vec::new();
    let mut has_to = false;
    for (index, (token, range)) in tokens.iter().enumerate() {
        match *token {
            Token::Number => number = true,
            Token::Symbol(c) if CURRENCY_SYMBOLS.contains(&c) => currency = true,
            Token::Symbol(c) if OPERATORS.contains(&c) => operator = true,
            Token::Symbol(_) => {}
            Token::Word(word) => {
                let lower = word.to_lowercase();
                let previous = index.checked_sub(1).map(|at| tokens[at].0);
                let between = previous.is_some() && index + 1 < tokens.len();
                if between && (lower == "to" || lower == "in") {
                    has_to |= lower == "to";
                    links.push(range.clone());
                    continue;
                }
                // A unit or currency word counts where a quantity has one: after a number, or
                // after the `to`/`in` of a conversion.
                let quantity = match previous {
                    Some(Token::Number) => true,
                    Some(Token::Word(word)) => matches!(word.to_lowercase().as_str(), "to" | "in"),
                    _ => false,
                };
                if ISO_CURRENCIES.contains(&lower.as_str()) || CURRENCY_NAMES.contains(&lower.as_str()) {
                    currency |= quantity;
                } else if UNITS.contains(&lower.as_str()) {
                    unit |= quantity;
                } else if FUNCTIONS.contains(&lower.as_str()) {
                    operator = true;
                } else if !LINKING.contains(&lower.as_str()) && lower.chars().count() > 1 {
                    unknown = true;
                }
            }
        }
    }
    let conversion = !links.is_empty();
    let calculation = forced || (number && (conversion || ((operator || unit || currency) && !unknown)));
    if !calculation {
        return None;
    }
    let mut query = text.to_owned();
    if let Some(last) = links.last().filter(|_| !has_to) {
        query.replace_range(last.clone(), "to");
    }
    let kind = if currency {
        CalcKind::Currency
    } else if unit || conversion {
        CalcKind::Conversion
    } else {
        CalcKind::Math
    };
    Some(Calculation { query, kind })
}

/// `text` with every comma between two digits made a point: `1,5 + 1` → `1.5 + 1`, for a user
/// whose locale writes decimal commas.
pub fn points_for_commas(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    chars
        .iter()
        .enumerate()
        .map(|(at, &c)| {
            let between_digits = c == ','
                && at > 0
                && chars[at - 1].is_ascii_digit()
                && chars.get(at + 1).is_some_and(|next| next.is_ascii_digit());
            if between_digits { '.' } else { c }
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// The user's decimal separator
// ---------------------------------------------------------------------------------------------

/// The locale that decides how numbers are written: `LC_ALL`, else `LC_NUMERIC`, else `LANG`
/// (POSIX's order); `None` means the C locale.
pub fn numeric_locale(var: impl Fn(&str) -> Option<OsString>) -> Option<String> {
    ["LC_ALL", "LC_NUMERIC", "LANG"]
        .into_iter()
        .filter_map(|name| var(name)?.into_string().ok())
        .find(|value| !value.is_empty())
}

/// Whether `locale` writes a decimal comma; `None` when it is not installed.
///
/// Read through `newlocale`/`nl_langinfo_l` rather than `setlocale`/`localeconv` (01's wording):
/// `setlocale` would change the numeric locale of the whole helper, and with it how the C
/// libraries it hosts (PipeWire's among them) parse and print numbers.
pub fn decimal_comma_of(locale: &str) -> Option<bool> {
    let name = CString::new(locale).ok()?;
    // SAFETY: `name` is a valid C string; the locale object is only read here and freed once.
    unsafe {
        let loc = libc::newlocale(libc::LC_NUMERIC_MASK, name.as_ptr(), std::ptr::null_mut());
        if loc.is_null() {
            return None;
        }
        let radix = libc::nl_langinfo_l(libc::RADIXCHAR, loc);
        let comma = !radix.is_null() && CStr::from_ptr(radix).to_bytes() == b",";
        libc::freelocale(loc);
        Some(comma)
    }
}

/// Whether this process's user writes decimal commas, read once at the service's start.
fn user_decimal_comma() -> bool {
    numeric_locale(|name| std::env::var_os(name))
        .and_then(|locale| decimal_comma_of(&locale))
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------------------------
// qalc
// ---------------------------------------------------------------------------------------------

/// The qalc to run: the seam's, none, or the first on `PATH`.
pub fn find_qalc(seams: &Seams, path: Option<OsString>) -> Option<PathBuf> {
    match &seams.qalc {
        Some(Qalc::None) => None,
        Some(Qalc::Path(qalc)) => Some(qalc.clone()),
        None => std::env::split_paths(&path?)
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join("qalc"))
            .find(|qalc| {
                qalc.metadata()
                    .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
            }),
    }
}

/// What a run of qalc gave.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QalcOutcome {
    Answer(String),
    /// The answer is the query again: qalc had nothing to calculate.
    Unchanged,
    /// Killed after [`QALC_PATIENCE`].
    TimedOut,
    /// It could not be run, exited with an error or said nothing.
    Failed(String),
}

/// A qalc command with `args`: `env` first (the tests' locale), then the numeric locale that makes
/// its answers use a decimal point. Killed when dropped.
fn qalc_command(qalc: &Path, args: &[&str], env: &[(&str, &str)]) -> Command {
    let mut command = Command::new(qalc);
    command
        .args(args)
        .envs(env.iter().copied())
        // `LC_ALL` would override `LC_NUMERIC`.
        .env_remove("LC_ALL")
        .env("LC_NUMERIC", "C.UTF-8")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    command
}

/// Asks `qalc` for `query` (after `--`, so a query starting with `-` is never an option).
pub async fn run_qalc(qalc: &Path, query: &str, env: &[(&str, &str)]) -> QalcOutcome {
    let mut child = match qalc_command(qalc, &["-t", "-m", QALC_TIME_LIMIT_MS, "--", query], env).spawn() {
        Ok(child) => child,
        Err(err) => return QalcOutcome::Failed(format!("cannot run {}: {err}", qalc.display())),
    };
    let stdout = child.stdout.take().expect("stdout is piped");
    let answer = async {
        let mut output = Vec::new();
        stdout
            .take(QALC_OUTPUT_CAP)
            .read_to_end(&mut output)
            .await
            .map_err(|err| format!("cannot read its output: {err}"))?;
        let status = child.wait().await.map_err(|err| format!("cannot wait for it: {err}"))?;
        Ok::<_, String>((status, output))
    };
    let (status, output) = match tokio::time::timeout(QALC_PATIENCE, answer).await {
        Ok(Ok(done)) => done,
        Ok(Err(err)) => return QalcOutcome::Failed(err),
        // Dropping the child kills it.
        Err(_) => return QalcOutcome::TimedOut,
    };
    let output = String::from_utf8_lossy(&output);
    let output = output.trim();
    if !status.success() {
        return QalcOutcome::Failed(format!("it exited with {status}"));
    }
    if output.is_empty() {
        return QalcOutcome::Failed("it said nothing".into());
    }
    if unchanged(query, output) {
        return QalcOutcome::Unchanged;
    }
    QalcOutcome::Answer(output.to_owned())
}

/// Whether `answer` only restates `query`: equal but for spaces, case and the typography of
/// minus, times and division (`1/0` → `1 / 0`, `3 m + 2` → `3 m + 2`).
fn unchanged(query: &str, answer: &str) -> bool {
    let canonical = |text: &str| -> String {
        text.chars()
            .filter(|c| !c.is_whitespace())
            .map(|c| match c {
                '\u{2212}' => '-',
                '×' | '·' | '⋅' => '*',
                '÷' | '∕' => '/',
                c => c,
            })
            .flat_map(char::to_lowercase)
            .collect()
    };
    canonical(query) == canonical(answer)
}

// ---------------------------------------------------------------------------------------------
// fend
// ---------------------------------------------------------------------------------------------

/// Interrupts fend at its deadline or when the query was superseded.
struct Budget<'a> {
    deadline: std::time::Instant,
    cancelled: &'a AtomicBool,
}

impl fend_core::Interrupt for Budget<'_> {
    fn should_interrupt(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed) || std::time::Instant::now() >= self.deadline
    }
}

/// Converts currencies with the ECB's rates: fend asks how many of a currency one base unit (a
/// euro here) buys.
struct RatesHandler(Arc<Rates>);

impl fend_core::ExchangeRateFnV2 for RatesHandler {
    fn relative_to_base_currency(
        &self,
        currency: &str,
        _options: &fend_core::ExchangeRateFnV2Options,
    ) -> Result<f64, Box<dyn std::error::Error + Send + Sync + 'static>> {
        self.0
            .per_euro(currency)
            .ok_or_else(|| format!("no rate for {currency}").into())
    }
}

/// fend's answer to `query` within `budget`; `None` for an error, a bare unit, nothing, or the
/// query again. fend marks inexact answers `approx. `, which the launcher does not show.
pub fn fend(query: &str, rates: Option<Arc<Rates>>, cancelled: &AtomicBool, budget: Duration) -> Option<String> {
    let mut context = fend_core::Context::new();
    if let Some(rates) = rates {
        context.set_exchange_rate_handler_v2(RatesHandler(rates));
    }
    let interrupt = Budget {
        deadline: std::time::Instant::now() + budget,
        cancelled,
    };
    let result = fend_core::evaluate_with_interrupt(&fend_query(query), &mut context, &interrupt).ok()?;
    if result.output_is_empty() {
        return None;
    }
    let answer = result.get_main_result().trim();
    let answer = answer.strip_prefix("approx. ").unwrap_or(answer).trim();
    (!answer.is_empty() && !answer.contains('\n') && !unchanged(query, answer)).then(|| answer.to_owned())
}

/// `query` as fend reads it: ISO currency codes are upper case in fend (`eur` is not a unit of
/// its, `EUR` is).
fn fend_query(query: &str) -> String {
    let mut out = String::with_capacity(query.len());
    let mut last = 0;
    for (token, range) in tokens(query) {
        let Token::Word(word) = token else { continue };
        if word.len() == 3 && ISO_CURRENCIES.contains(&word.to_ascii_lowercase().as_str()) {
            out.push_str(&query[last..range.start]);
            out.push_str(&word.to_ascii_uppercase());
            last = range.end;
        }
    }
    out.push_str(&query[last..]);
    out
}

/// Sets its flag when dropped: a cancelled query's fend stops at its next check.
struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// fend on the blocking pool.
async fn fend_async(query: String, rates: Option<Arc<Rates>>, kind: CalcKind) -> Option<CalcResult> {
    let cancelled = Arc::new(AtomicBool::new(false));
    let _guard = CancelOnDrop(cancelled.clone());
    let answer = tokio::task::spawn_blocking(move || fend(&query, rates, &cancelled, FEND_BUDGET))
        .await
        .ok()
        .flatten()?;
    shape(&answer, kind, CalcEngine::Fend)
}

// ---------------------------------------------------------------------------------------------
// The rates
// ---------------------------------------------------------------------------------------------

/// The ECB's euro reference rates: how many of each currency one euro buys.
#[derive(Clone, Debug, PartialEq)]
pub struct Rates {
    per_euro: HashMap<String, f64>,
}

impl Rates {
    /// How many of `currency` (an ISO code, any case) one euro buys.
    pub fn per_euro(&self, currency: &str) -> Option<f64> {
        self.per_euro.get(&currency.to_ascii_uppercase()).copied()
    }
}

/// The rates of the ECB's `eurofxref-daily.xml`: every `<Cube currency='USD' rate='1.17'/>`, and
/// the euro itself. `None` when the file holds no valid rate.
pub fn parse_rates(xml: &[u8]) -> Option<Rates> {
    if xml.len() > RATES_CAP {
        return None;
    }
    let text = std::str::from_utf8(xml).ok()?;
    let mut per_euro = HashMap::new();
    for tag in text.split("<Cube").skip(1) {
        let tag = &tag[..tag.find('>').unwrap_or(tag.len())];
        let (Some(currency), Some(rate)) = (attribute(tag, "currency"), attribute(tag, "rate")) else {
            continue;
        };
        let Ok(rate) = rate.trim().parse::<f64>() else { continue };
        if currency.len() == 3 && currency.bytes().all(|b| b.is_ascii_uppercase()) && rate.is_finite() && rate > 0.0 {
            per_euro.insert(currency.to_owned(), rate);
        }
    }
    if per_euro.is_empty() {
        return None;
    }
    per_euro.insert("EUR".to_owned(), 1.0);
    Some(Rates { per_euro })
}

/// The value of `name='…'` (or `"…"`) in a tag's text.
fn attribute<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let mut rest = tag;
    loop {
        let at = rest.find(name)?;
        let before = rest[..at].chars().next_back();
        let after = rest[at + name.len()..].trim_start();
        rest = &rest[at + name.len()..];
        if before.is_some_and(|c| !c.is_whitespace()) {
            continue;
        }
        let Some(value) = after.strip_prefix('=') else { continue };
        let value = value.trim_start();
        let quote = value.chars().next().filter(|q| matches!(q, '\'' | '"'))?;
        let value = &value[1..];
        return value.find(quote).map(|end| &value[..end]);
    }
}

/// The kept `rates.xml`, when it is readable and holds rates.
fn load_rates(path: &Path) -> Option<Rates> {
    let bytes = std::fs::read(path).ok()?;
    parse_rates(&bytes)
}

/// How long ago `path` was modified; `None` when it does not exist.
fn age(path: &Path) -> Option<Duration> {
    let modified = path.metadata().ok()?.modified().ok()?;
    Some(SystemTime::now().duration_since(modified).unwrap_or_default())
}

/// The age of qalc's newest file in its data directory (it writes its rates there).
fn newest_age(dir: &Path) -> Option<Duration> {
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter_map(|entry| age(&entry.path()))
        .min()
}

/// What keeps the rates fresh.
enum Keeper {
    /// Fetches the ECB's file for fend and keeps it as `rates.xml`.
    Ecb { http: Http, url: String, file: PathBuf },
    /// Lets qalc refresh its own.
    Qalc { qalc: PathBuf, dir: PathBuf },
}

impl Keeper {
    /// Which keeper `engine` needs; none without `currency_rates`, offline, or in a test that set
    /// fixture URLs but not this one.
    fn plan(engine: &Engine, currency_rates: bool, cx: &ServiceCx) -> Option<Keeper> {
        if !currency_rates || cx.seams.offline {
            return None;
        }
        match engine {
            Engine::Off => None,
            Engine::Fend => {
                let url = match (&cx.seams.rates_url, cx.seams.test_urls()) {
                    (Some(url), _) => url.clone(),
                    (None, true) => return None,
                    (None, false) => ECB_URL.to_owned(),
                };
                Some(Keeper::Ecb {
                    http: Http::new(&cx.seams),
                    url,
                    file: cx.dirs.state.join(RATES_FILE),
                })
            }
            Engine::Qalc { .. } if cx.seams.test_urls() => None,
            Engine::Qalc { path, .. } => Some(Keeper::Qalc {
                qalc: path.clone(),
                dir: cx.dirs.qalculate.clone(),
            }),
        }
    }

    /// Refreshes the rates when they are a day old, then daily (hourly after a failure).
    async fn run(self, rates: SharedRates) {
        let kept = match &self {
            Keeper::Ecb { file, .. } => file.clone(),
            Keeper::Qalc { dir, .. } => dir.clone(),
        };
        let qalc = matches!(self, Keeper::Qalc { .. });
        let old = tokio::task::spawn_blocking(move || if qalc { newest_age(&kept) } else { age(&kept) })
            .await
            .ok()
            .flatten();
        let mut wait = old.map_or(Duration::ZERO, |old| RATES_EVERY.saturating_sub(old));
        loop {
            tokio::time::sleep(wait).await;
            wait = match self.refresh(&rates).await {
                Ok(()) => RATES_EVERY,
                Err(err) => {
                    tracing::warn!("calculator: the currency rates were not refreshed: {err}");
                    RATES_RETRY
                }
            };
        }
    }

    async fn refresh(&self, rates: &SharedRates) -> Result<(), String> {
        match self {
            Keeper::Ecb { http, url, file } => {
                let body = http.get(url, RATES_CAP).await.map_err(|err| err.to_string())?;
                let parsed = parse_rates(&body).ok_or("the answer holds no rates")?;
                let file = file.clone();
                tokio::task::spawn_blocking(move || {
                    if let Some(dir) = file.parent() {
                        crate::persist::create_dir(dir)?;
                    }
                    crate::persist::write_atomic(&file, &body)
                })
                .await
                .map_err(|err| err.to_string())?
                .map_err(|err| format!("cannot keep {RATES_FILE}: {err}"))?;
                if let Ok(mut rates) = rates.lock() {
                    *rates = Some(Arc::new(parsed));
                }
                tracing::debug!("calculator: new currency rates");
                Ok(())
            }
            Keeper::Qalc { qalc, .. } => {
                let mut update = qalc_command(qalc, &["-e", "-t", "1"], &[]);
                update.stdout(Stdio::null());
                let status = tokio::time::timeout(QALC_UPDATE_PATIENCE, async {
                    update
                        .spawn()
                        .map_err(|err| format!("cannot run qalc: {err}"))?
                        .wait()
                        .await
                        .map_err(|err| err.to_string())
                })
                .await
                .map_err(|_| format!("qalc -e took longer than {}s", QALC_UPDATE_PATIENCE.as_secs()))??;
                status
                    .success()
                    .then_some(())
                    .ok_or_else(|| format!("qalc -e exited with {status}"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::thread::JoinHandle;

    use skarn_panel_proto::BUILD_ID;
    use skarn_panel_proto::panel::{ImageSizes, ReqId, SkarnHello, ToHelper, ToSkarn, WatchSet};
    use skarn_panel_proto::testing::Peer;

    use super::*;
    use crate::{BusAddresses, Dirs, Environment, Exit, serve};

    /// A day of the ECB's reference rates (their format, with a rate of 11.015 SEK to the euro).
    const RATES_FIXTURE: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>
<gesmes:Envelope xmlns:gesmes=\"http://www.gesmes.org/xml/2002-08-01\" xmlns=\"http://www.ecb.int/vocabulary/2002-08-01/eurofxref\">
\t<gesmes:subject>Reference rates</gesmes:subject>
\t<gesmes:Sender>
\t\t<gesmes:name>European Central Bank</gesmes:name>
\t</gesmes:Sender>
\t<Cube>
\t\t<Cube time='2026-09-25'>
\t\t\t<Cube currency='USD' rate='1.1712'/>
\t\t\t<Cube currency='JPY' rate='173.85'/>
\t\t\t<Cube currency='GBP' rate='0.87210'/>
\t\t\t<Cube currency='NOK' rate='11.6505'/>
\t\t\t<Cube currency='SEK' rate='11.015'/>
\t\t</Cube>
\t</Cube>
</gesmes:Envelope>
";

    fn math(query: &str) -> Option<Calculation> {
        Some(Calculation {
            query: query.into(),
            kind: CalcKind::Math,
        })
    }

    fn kind(query: &str) -> Option<CalcKind> {
        classify(query).map(|calculation| calculation.kind)
    }

    #[test]
    fn the_classifier_keeps_searches_away_from_the_engines() {
        let table: &[(&str, Option<CalcKind>)] = &[
            ("1 + 5", Some(CalcKind::Math)),
            ("1+5", Some(CalcKind::Math)),
            ("2^0.5", Some(CalcKind::Math)),
            ("-5+3", Some(CalcKind::Math)),
            ("sqrt 2", Some(CalcKind::Math)),
            ("sqrt(2)", Some(CalcKind::Math)),
            ("2 pi", Some(CalcKind::Math)),
            ("1,5 + 1", Some(CalcKind::Math)),
            ("15% * 80", Some(CalcKind::Math)),
            ("x+1=3", Some(CalcKind::Math)),
            ("=firefox", Some(CalcKind::Math)),
            ("= 3*4", Some(CalcKind::Math)),
            ("5 km", Some(CalcKind::Conversion)),
            ("10km to mi", Some(CalcKind::Conversion)),
            ("5 ft in cm", Some(CalcKind::Conversion)),
            ("100 °C to °F", Some(CalcKind::Conversion)),
            ("2 kg + 300 g", Some(CalcKind::Conversion)),
            ("5 furlongs to m", Some(CalcKind::Conversion)),
            ("10 eur to sek", Some(CalcKind::Currency)),
            ("10 EUR in SEK", Some(CalcKind::Currency)),
            ("$10", Some(CalcKind::Currency)),
            ("20 dollars to kronor", Some(CalcKind::Currency)),
            ("firefox", None),
            ("Visual Studio Code", None),
            ("", None),
            ("   ", None),
            ("=", None),
            ("42", None),
            ("firefox 2", None),
            ("gtk-3 demo", None),
            ("foo+1", None),
            ("php 8", None),
            ("km", None),
            ("to be or not to be", None),
            ("log in", None),
        ];
        for (query, expected) in table {
            assert_eq!(kind(query), *expected, "{query:?}");
        }
    }

    #[test]
    fn conversions_are_sent_with_to() {
        assert_eq!(classify("5 ft in cm").unwrap().query, "5 ft to cm");
        assert_eq!(classify("10 EUR IN SEK").unwrap().query, "10 EUR to SEK");
        // `in` is inches here: it already has its `to`, or ends the query.
        assert_eq!(classify("5 in to cm").unwrap().query, "5 in to cm");
        assert_eq!(classify("3 in").unwrap().query, "3 in");
        assert_eq!(classify("  = 3*4 "), math("3*4"));
        assert_eq!(classify("1 + 5"), math("1 + 5"));
    }

    #[test]
    fn commas_between_digits_become_points() {
        assert_eq!(points_for_commas("1,5 + 1"), "1.5 + 1");
        assert_eq!(points_for_commas("max(1, 2)"), "max(1, 2)");
        assert_eq!(points_for_commas("12,50 eur,sek"), "12.50 eur,sek");
        assert_eq!(points_for_commas(",5"), ",5");
        assert_eq!(points_for_commas("5,"), "5,");
    }

    #[test]
    fn the_numeric_locale_follows_posix_order() {
        let vars = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| OsString::from(value))
            }
        };
        assert_eq!(
            numeric_locale(vars(&[("LANG", "en_US.UTF-8"), ("LC_NUMERIC", "sv_SE.UTF-8")])),
            Some("sv_SE.UTF-8".into())
        );
        assert_eq!(
            numeric_locale(vars(&[("LC_ALL", "de_DE.UTF-8"), ("LC_NUMERIC", "C")])),
            Some("de_DE.UTF-8".into())
        );
        assert_eq!(numeric_locale(vars(&[("LC_ALL", ""), ("LANG", "C")])), Some("C".into()));
        assert_eq!(numeric_locale(vars(&[])), None);
        assert_eq!(decimal_comma_of("C"), Some(false));
        assert_eq!(decimal_comma_of("POSIX"), Some(false));
        assert_eq!(decimal_comma_of("xx_NOWHERE.UTF-8"), None);
        if let Some(locale) = comma_locale() {
            assert_eq!(decimal_comma_of(locale), Some(true));
        }
    }

    /// An installed locale with a decimal comma, if any.
    fn comma_locale() -> Option<&'static str> {
        let found = [
            "de_DE.UTF-8",
            "sv_SE.UTF-8",
            "en_SE.UTF-8",
            "fr_FR.UTF-8",
            "nl_NL.UTF-8",
            "es_ES.UTF-8",
            "ru_RU.UTF-8",
        ]
        .into_iter()
        .find(|locale| decimal_comma_of(locale) == Some(true));
        if found.is_none() {
            eprintln!("note: no locale with a decimal comma is installed");
        }
        found
    }

    #[test]
    fn answers_are_shaped_for_the_row_and_the_clipboard() {
        assert_eq!(
            shape("\u{2212}2", CalcKind::Math, CalcEngine::Qalc),
            Some(CalcResult {
                display: "= \u{2212}2".into(),
                copy: "-2".into(),
                kind: CalcKind::Math,
                engine: CalcEngine::Qalc,
            })
        );
        let currency = shape(" 110.15 SEK\n", CalcKind::Currency, CalcEngine::Fend).unwrap();
        assert_eq!(
            (currency.display.as_str(), currency.copy.as_str()),
            ("110.15 SEK", "110.15 SEK")
        );
        assert_eq!(shape("", CalcKind::Math, CalcEngine::Qalc), None);
        assert_eq!(shape("1\n2", CalcKind::Math, CalcEngine::Qalc), None);
        assert_eq!(
            shape(&"9".repeat(bounds::STRING), CalcKind::Math, CalcEngine::Qalc),
            None
        );
        assert!(unchanged("1/0", "1 / 0"));
        assert!(unchanged("3 m + 2", "3 m + 2"));
        assert!(unchanged("-2*3", "\u{2212}2 × 3"));
        assert!(!unchanged("1+5", "6"));
    }

    #[test]
    fn the_ecb_file_parses() {
        let rates = parse_rates(RATES_FIXTURE.as_bytes()).unwrap();
        assert_eq!(rates.per_euro("SEK"), Some(11.015));
        assert_eq!(rates.per_euro("usd"), Some(1.1712));
        assert_eq!(rates.per_euro("EUR"), Some(1.0));
        assert_eq!(rates.per_euro("XXX"), None);
        let double = br#"<Cube><Cube currency="CHF" rate="0.93"/><Cube currency="bad" rate="1"/>
            <Cube currency='NaN' rate='x'/><Cube currency='ISK' rate='-1'/></Cube>"#;
        let rates = parse_rates(double).unwrap();
        assert_eq!(rates.per_euro("CHF"), Some(0.93));
        assert_eq!(rates.per_euro.len(), 2, "CHF and EUR only: {:?}", rates.per_euro);
        assert_eq!(parse_rates(b"<html>no rates</html>"), None);
        assert_eq!(parse_rates(&[0xff, 0xfe]), None);
        assert_eq!(attribute(" xcurrency='A' currency='SEK'", "currency"), Some("SEK"));
    }

    #[test]
    fn fend_answers_arithmetic_units_and_currencies() {
        let never = AtomicBool::new(false);
        let fend = |query: &str, rates: Option<Arc<Rates>>| super::fend(query, rates, &never, FEND_BUDGET);
        assert_eq!(fend("1 + 5", None).as_deref(), Some("6"));
        assert_eq!(fend("2^0.5", None).as_deref(), Some("1.4142135624"));
        assert_eq!(fend("5 km to m", None).as_deref(), Some("5000 m"));
        assert_eq!(fend("42", None), None, "the query again");
        assert_eq!(fend("1 +", None), None, "an error");
        assert_eq!(fend("10 eur to sek", None), None, "no rates, no currencies");
        let rates = Arc::new(parse_rates(RATES_FIXTURE.as_bytes()).unwrap());
        assert_eq!(
            fend("10 eur to sek", Some(rates.clone())).as_deref(),
            Some("110.15 SEK")
        );
        assert_eq!(fend("10 EUR to SEK", Some(rates)).as_deref(), Some("110.15 SEK"));
        assert_eq!(fend_query("10 eur to sek"), "10 EUR to SEK");
        assert_eq!(fend_query("tokyo 3 try"), "tokyo 3 TRY");

        let cancelled = AtomicBool::new(true);
        assert_eq!(super::fend("2^0.5", None, &cancelled, FEND_BUDGET), None, "interrupted");
    }

    #[test]
    fn engines_follow_the_mode() {
        let qalc = Path::new("/usr/bin/qalc");
        assert_eq!(Engine::choose(CalcMode::Off, Some(qalc)), Engine::Off);
        assert_eq!(Engine::choose(CalcMode::Builtin, Some(qalc)), Engine::Fend);
        assert_eq!(Engine::choose(CalcMode::Auto, None), Engine::Fend);
        assert_eq!(
            Engine::choose(CalcMode::Auto, Some(qalc)),
            Engine::Qalc {
                path: qalc.into(),
                fallback: true
            }
        );
        assert_eq!(
            Engine::choose(CalcMode::Qalc, Some(qalc)),
            Engine::Qalc {
                path: qalc.into(),
                fallback: false
            }
        );
        assert_eq!(Engine::choose(CalcMode::Qalc, None), Engine::Off);
        assert_eq!(state(CalcMode::Off, Some(qalc)), ServiceState::Disabled);
        assert_eq!(state(CalcMode::Auto, None), ServiceState::Ready);
        assert!(matches!(
            state(CalcMode::Qalc, None),
            ServiceState::Unavailable {
                reason: Unavailable::NotInstalled,
                ..
            }
        ));
    }

    #[test]
    fn qalc_is_found_by_its_seam_or_on_path() {
        let dir = tempfile::tempdir().unwrap();
        let qalc = dir.path().join("qalc");
        std::fs::write(&qalc, "#!/bin/sh\n").unwrap();
        let path = Some(OsString::from(dir.path()));
        assert_eq!(find_qalc(&Seams::default(), path.clone()), None, "not executable");
        std::fs::set_permissions(&qalc, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(find_qalc(&Seams::default(), path.clone()), Some(qalc.clone()));
        let none = Seams {
            qalc: Some(Qalc::None),
            ..Seams::default()
        };
        assert_eq!(find_qalc(&none, path.clone()), None);
        let named = Seams {
            qalc: Some(Qalc::Path("/opt/qalc".into())),
            ..Seams::default()
        };
        assert_eq!(find_qalc(&named, path), Some("/opt/qalc".into()));
        assert_eq!(find_qalc(&Seams::default(), None), None);
    }

    /// The system's qalc, or `None` with a `SKIP:` line.
    fn system_qalc() -> Option<PathBuf> {
        let qalc = find_qalc(&Seams::default(), std::env::var_os("PATH"));
        if qalc.is_none() {
            eprintln!("SKIP: qalc is not installed");
        }
        qalc
    }

    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    #[test]
    fn qalc_answers_with_a_point_whatever_the_locale() {
        let Some(qalc) = system_qalc() else { return };
        let locale = comma_locale().unwrap_or("de_DE.UTF-8");
        for env in [
            &[("LC_NUMERIC", locale)][..],
            &[("LC_ALL", locale), ("LC_NUMERIC", locale), ("LANG", locale)][..],
            &[("LC_NUMERIC", "C")][..],
        ] {
            assert_eq!(
                block_on(run_qalc(&qalc, "2^0.5", env)),
                QalcOutcome::Answer("1.414213562".into()),
                "{env:?}"
            );
        }
        assert_eq!(block_on(run_qalc(&qalc, "1/0", &[])), QalcOutcome::Unchanged);
        assert_eq!(
            block_on(run_qalc(&qalc, "-5+3", &[])),
            QalcOutcome::Answer("\u{2212}2".into())
        );
    }

    #[test]
    fn a_decimal_comma_is_read_as_a_point() {
        let Some(qalc) = system_qalc() else { return };
        let engine = Engine::Qalc {
            path: qalc,
            fallback: false,
        };
        let answer = block_on(evaluate(engine.clone(), "1,5 + 1", true, None)).unwrap();
        assert_eq!((answer.display.as_str(), answer.copy.as_str()), ("= 2.5", "2.5"));
        assert_eq!(answer.engine, CalcEngine::Qalc);
        assert_eq!(
            block_on(evaluate(engine.clone(), "5 ft in cm", false, None))
                .unwrap()
                .copy,
            "152.4 cm"
        );
        assert_eq!(block_on(evaluate(engine, "firefox", false, None)), None);
        let fend = block_on(evaluate(Engine::Fend, "1,5 + 1", true, None)).unwrap();
        assert_eq!((fend.copy.as_str(), fend.engine), ("2.5", CalcEngine::Fend));
    }

    // -----------------------------------------------------------------------------------------
    // The service, against a fake Skarn
    // -----------------------------------------------------------------------------------------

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

    fn config(root: &Path, calculator: CalcMode, currency_rates: bool) -> PanelHelperConfig {
        PanelHelperConfig {
            favourites_file: root.join("favourites.json"),
            calculator,
            currency_rates,
            weather: None,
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

    /// A helper core serving only the calculator, and the fake Skarn's end of its link. No bus
    /// is named.
    struct Helper {
        peer: Peer,
        thread: Option<JoinHandle<Exit>>,
        statuses: Vec<ServiceState>,
        next_req: u32,
    }

    impl Helper {
        fn start(root: &Path, seams: Seams, calculator: CalcMode, currency_rates: bool) -> Helper {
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
                config: config(root, calculator, currency_rates),
                sizes: ImageSizes::default(),
                held_images: Vec::new(),
                locked: false,
                watch: WatchSet::empty(),
            };
            let thread = std::thread::spawn(move || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(serve(theirs, hello, env, vec![spec()], std::future::pending()))
            });
            Helper {
                peer,
                thread: Some(thread),
                statuses: Vec::new(),
                next_req: 1,
            }
        }

        fn send(&self, msg: ToHelper) {
            self.peer.send(&msg, Vec::new()).unwrap();
        }

        /// Asks `query`; returns the request's id.
        fn ask(&mut self, generation: u64, query: &str) -> ReqId {
            let req = ReqId(self.next_req);
            self.next_req += 1;
            self.send(ToHelper::Request {
                req,
                body: Req::Calc {
                    generation,
                    query: query.into(),
                },
            });
            req
        }

        /// The next reply; the calculator's statuses on the way are kept.
        fn reply(&mut self) -> (ReqId, Result<Answer, Failure>) {
            loop {
                match self.peer.recv::<ToSkarn>().expect("a message from the helper").0 {
                    ToSkarn::Reply { req, result } => return (req, result),
                    ToSkarn::Status {
                        service: Service::Calc,
                        state,
                    } => self.statuses.push(state),
                    _ => {}
                }
            }
        }

        /// The answer to `query`.
        fn calc(&mut self, query: &str) -> Option<CalcResult> {
            let req = self.ask(1, query);
            match self.reply() {
                (got, Ok(Answer::Calc(result))) if got == req => result,
                other => panic!("{query:?}: {other:?}"),
            }
        }

        fn stop(mut self) {
            self.send(ToHelper::Shutdown);
            assert_eq!(self.thread.take().unwrap().join().unwrap(), Exit::Normal);
        }
    }

    /// A fake qalc: `body` after the shell's line; run once first so that the file is no longer
    /// open for writing anywhere (a concurrent fork of another test may briefly hold it, and
    /// exec then fails with ETXTBSY).
    fn fake_qalc(dir: &Path, body: &str) -> PathBuf {
        let qalc = dir.join("qalc");
        std::fs::write(&qalc, format!("#!/bin/sh\n[ \"$1\" = probe ] && exit 0\n{body}\n")).unwrap();
        std::fs::set_permissions(&qalc, std::fs::Permissions::from_mode(0o755)).unwrap();
        for _ in 0..100 {
            match std::process::Command::new(&qalc).arg("probe").status() {
                Ok(status) if status.success() => return qalc,
                _ => std::thread::sleep(Duration::from_millis(20)),
            }
        }
        panic!("the fake qalc does not run");
    }

    /// Whether the process `pid` has ended (gone, or a zombie waiting to be reaped).
    fn ended(pid: u32) -> bool {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Err(_) => true,
            Ok(stat) => stat
                .rsplit_once(')')
                .is_some_and(|(_, rest)| rest.trim_start().starts_with('Z')),
        }
    }

    #[test]
    fn a_newer_generation_cancels_the_older_process() {
        let root = tempfile::tempdir().unwrap();
        let first = root.path().join("first");
        let qalc = fake_qalc(
            root.path(),
            &format!(
                "if [ -e {first} ]; then echo 7; exit 0; fi\necho $$ > {first}.tmp && mv {first}.tmp {first}\nexec sleep 30",
                first = first.display()
            ),
        );
        let seams = Seams {
            qalc: Some(Qalc::Path(qalc)),
            offline: true,
            ..Seams::default()
        };
        let mut helper = Helper::start(root.path(), seams, CalcMode::Qalc, false);
        let old = helper.ask(1, "1+1");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !first.exists() {
            assert!(std::time::Instant::now() < deadline, "the first qalc never started");
            std::thread::sleep(Duration::from_millis(10));
        }
        let pid: u32 = std::fs::read_to_string(&first).unwrap().trim().parse().unwrap();
        let new = helper.ask(2, "2+2");
        let mut replies = [helper.reply(), helper.reply()];
        replies.sort_by_key(|(req, _)| req.0);
        assert_eq!(replies[0], (old, Err(Failure::Gone)));
        assert_eq!(
            replies[1],
            (
                new,
                Ok(Answer::Calc(Some(CalcResult {
                    display: "= 7".into(),
                    copy: "7".into(),
                    kind: CalcKind::Math,
                    engine: CalcEngine::Qalc,
                })))
            )
        );
        while !ended(pid) {
            assert!(std::time::Instant::now() < deadline, "the older qalc still runs");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(helper.statuses, [ServiceState::Ready]);
        helper.stop();
    }

    #[test]
    fn fend_answers_currencies_from_the_kept_rates() {
        let root = tempfile::tempdir().unwrap();
        let state = dirs(root.path()).state;
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(state.join(RATES_FILE), RATES_FIXTURE).unwrap();
        let seams = Seams {
            qalc: Some(Qalc::None),
            offline: true,
            ..Seams::default()
        };
        // `auto` without qalc: fend.
        let mut helper = Helper::start(root.path(), seams, CalcMode::Auto, true);
        assert_eq!(
            helper.calc("10 eur to sek"),
            Some(CalcResult {
                display: "110.15 SEK".into(),
                copy: "110.15 SEK".into(),
                kind: CalcKind::Currency,
                engine: CalcEngine::Fend,
            })
        );
        assert_eq!(helper.calc("1 + 5").map(|result| result.display), Some("= 6".into()));
        assert_eq!(helper.calc("firefox"), None);
        assert_eq!(helper.statuses, [ServiceState::Ready]);
        helper.stop();
    }

    #[test]
    fn the_rates_are_fetched_from_their_fixture_url() {
        let Some(_) = super::super::http::tests::curl() else {
            return;
        };
        let root = tempfile::tempdir().unwrap();
        let fixture = root.path().join("eurofxref-daily.xml");
        std::fs::write(&fixture, RATES_FIXTURE).unwrap();
        let seams = Seams {
            rates_url: Some(format!("file://{}", fixture.display())),
            qalc: Some(Qalc::None),
            ..Seams::default()
        };
        let mut helper = Helper::start(root.path(), seams, CalcMode::Builtin, true);
        let kept = dirs(root.path()).state.join(RATES_FILE);
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        let answer = loop {
            if let Some(answer) = helper.calc("10 eur to sek") {
                break answer;
            }
            assert!(std::time::Instant::now() < deadline, "no rates were fetched");
            std::thread::sleep(Duration::from_millis(50));
        };
        assert_eq!(answer.copy, "110.15 SEK");
        assert_eq!(std::fs::read_to_string(kept).unwrap(), RATES_FIXTURE);
        helper.stop();
    }

    #[test]
    fn a_failing_qalc_falls_back_to_fend_only_in_auto() {
        let root = tempfile::tempdir().unwrap();
        let qalc = fake_qalc(root.path(), "exit 3");
        let seams = Seams {
            qalc: Some(Qalc::Path(qalc)),
            offline: true,
            ..Seams::default()
        };
        let mut helper = Helper::start(root.path(), seams.clone(), CalcMode::Auto, false);
        let answer = helper.calc("2 * 21").unwrap();
        assert_eq!((answer.copy.as_str(), answer.engine), ("42", CalcEngine::Fend));
        // `qalc`: qalc alone.
        helper.send(ToHelper::Config(config(root.path(), CalcMode::Qalc, false)));
        assert_eq!(helper.calc("2 * 21"), None);
        helper.stop();
    }

    #[test]
    fn off_and_a_missing_qalc_answer_nothing() {
        let root = tempfile::tempdir().unwrap();
        let seams = Seams {
            qalc: Some(Qalc::None),
            offline: true,
            ..Seams::default()
        };
        let mut helper = Helper::start(root.path(), seams, CalcMode::Off, true);
        assert_eq!(helper.calc("1 + 5"), None);
        assert_eq!(helper.statuses, [ServiceState::Disabled]);
        helper.send(ToHelper::Config(config(root.path(), CalcMode::Qalc, true)));
        assert_eq!(helper.calc("1 + 5"), None);
        assert!(matches!(
            helper.statuses.last(),
            Some(ServiceState::Unavailable {
                reason: Unavailable::NotInstalled,
                ..
            })
        ));
        helper.send(ToHelper::Config(config(root.path(), CalcMode::Builtin, true)));
        assert_eq!(helper.calc("1 + 5").map(|result| result.copy), Some("6".into()));
        assert_eq!(helper.statuses.last(), Some(&ServiceState::Ready));
        // Nothing was fetched offline.
        assert!(!dirs(root.path()).state.join(RATES_FILE).exists());
        helper.stop();
    }
}
