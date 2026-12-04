//! XDG autostart: the programs a desktop session starts by itself.
//!
//! Applications and the user put desktop entries in `autostart` directories (the Desktop
//! Application Autostart Specification): `$XDG_CONFIG_HOME/autostart` (`~/.config/autostart`)
//! for the user, `/etc/xdg/autostart` (each of `$XDG_CONFIG_DIRS`) for the system. Skarn starts
//! them once, with `[general] startup`, when the session's own services are up
//! ([`Skarn::arm_startup_gate`]), unless `[general] autostart = false`.
//!
//! The rules are the specification's:
//!
//! - A file in a directory listed earlier replaces every file of the same name listed later,
//!   so `~/.config/autostart/foo.desktop` with `Hidden=true` switches the system's
//!   `foo.desktop` off.
//! - `Hidden=true` entries do not run, nor those whose `OnlyShowIn` does not name this desktop
//!   or whose `NotShowIn` does (`XDG_CURRENT_DESKTOP`: `skarn`, and what the user added to
//!   it), nor those whose `TryExec` program is not installed.
//!   `X-GNOME-Autostart-enabled=false`, which several settings tools write instead of
//!   `Hidden`, counts as well.
//! - `Exec` is split as the Desktop Entry Specification says, its field codes filled in or
//!   dropped (nothing is opened, so `%f` and `%u` are nothing), and run in `Path`.
//!   `Terminal=true` entries run in the launcher's terminal (`[panel.launcher] terminal`).
//!
//! Only a session on real hardware does this: a headless Skarn (the tests' compositor) starts
//! nothing of the user's.

use std::{
    collections::{BTreeMap, HashMap},
    ffi::OsStr,
    path::{Path, PathBuf},
};

use tracing::{debug, info, warn};

use crate::{
    config::{current_desktop, Command},
    state::Skarn,
};

/// An entry that is to run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// What it calls itself (`Name`), else its file's name.
    pub name: String,
    /// The program and its arguments.
    pub argv: Vec<String>,
    /// The directory to run it in (`Path`).
    pub cwd: Option<PathBuf>,
    /// `Terminal=true`: it wants a terminal to run in.
    pub terminal: bool,
}

/// Why an entry does not run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Skip {
    /// The file has no `[Desktop Entry]` group, or is not an application's.
    NotAnApplication,
    /// `Hidden=true`: the entry is deleted, as far as autostart goes.
    Hidden,
    /// `X-GNOME-Autostart-enabled=false`.
    Disabled,
    /// `OnlyShowIn` does not name this desktop.
    OnlyShowIn,
    /// `NotShowIn` names this desktop.
    NotShowIn,
    /// The `TryExec` program is not installed.
    TryExec(String),
    /// No `Exec`, or one that cannot be read.
    Exec(String),
}

impl std::fmt::Display for Skip {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Skip::NotAnApplication => f.write_str("not an application's desktop entry"),
            Skip::Hidden => f.write_str("Hidden=true"),
            Skip::Disabled => f.write_str("X-GNOME-Autostart-enabled=false"),
            Skip::OnlyShowIn => f.write_str("OnlyShowIn names other desktops"),
            Skip::NotShowIn => f.write_str("NotShowIn names this desktop"),
            Skip::TryExec(program) => write!(f, "TryExec: {program} is not installed"),
            Skip::Exec(why) => write!(f, "Exec: {why}"),
        }
    }
}

/// The autostart directories, the most important first: the user's (`$XDG_CONFIG_HOME`, else
/// `$HOME/.config`), then the system's (`$XDG_CONFIG_DIRS`, else `/etc/xdg`). Relative paths in
/// the variables are ignored, as the Base Directory Specification says.
pub fn directories(config_home: Option<&OsStr>, home: Option<&OsStr>, config_dirs: Option<&OsStr>) -> Vec<PathBuf> {
    let absolute = |path: &OsStr| Some(PathBuf::from(path)).filter(|path| path.is_absolute());
    let mut bases = Vec::new();
    match config_home.and_then(absolute) {
        Some(path) => bases.push(path),
        None => bases.extend(home.and_then(absolute).map(|home| home.join(".config"))),
    }
    let system: Vec<PathBuf> = config_dirs
        .map(|dirs| std::env::split_paths(dirs).filter(|path| path.is_absolute()).collect())
        .unwrap_or_default();
    if system.is_empty() {
        bases.push(PathBuf::from("/etc/xdg"));
    } else {
        bases.extend(system);
    }
    let mut directories: Vec<PathBuf> = Vec::new();
    for base in bases {
        let directory = base.join("autostart");
        if !directories.contains(&directory) {
            directories.push(directory);
        }
    }
    directories
}

/// The entry files of `directories`, by file name: of two files of one name, the one in the
/// directory listed first. In the order of their names, so that a session starts the same way
/// every time.
pub fn scan(directories: &[PathBuf]) -> BTreeMap<String, PathBuf> {
    let mut files = BTreeMap::new();
    for directory in directories {
        let Ok(entries) = std::fs::read_dir(directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(OsStr::to_str) else {
                continue;
            };
            if !name.ends_with(".desktop") || path.is_dir() {
                continue;
            }
            files.entry(name.to_owned()).or_insert(path);
        }
    }
    files
}

/// The keys of the file's `[Desktop Entry]` group (the unlocalised ones: `Name`, not
/// `Name[sv]`), their values unescaped. `None`: the file has no such group.
fn desktop_entry(text: &str) -> Option<HashMap<String, String>> {
    let mut keys = HashMap::new();
    let mut inside = false;
    let mut found = false;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            inside = line == "[Desktop Entry]";
            found |= inside;
            continue;
        }
        if !inside {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.contains('[') {
            continue;
        }
        // The first of a key that is there twice, as the launchers read it.
        keys.entry(key.to_owned()).or_insert_with(|| unescape(value.trim()));
    }
    found.then_some(keys)
}

/// A string value's escapes: `\s`, `\n`, `\t`, `\r` and `\\`. Anything else after a backslash
/// stays as written.
fn unescape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('s') => out.push(' '),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

fn is_true(keys: &HashMap<String, String>, key: &str) -> bool {
    keys.get(key).is_some_and(|value| value == "true")
}

/// The names of a `;`-separated list.
fn list(value: &str) -> impl Iterator<Item = &str> {
    value.split(';').map(str::trim).filter(|name| !name.is_empty())
}

/// What an `Exec` line's field codes stand for.
struct Fields<'a> {
    /// `%c`: the entry's name.
    name: &'a str,
    /// `%i`: the entry's icon, as `--icon <icon>`.
    icon: Option<&'a str>,
    /// `%k`: the entry's file.
    file: &'a str,
}

/// Splits an `Exec` value into the program and its arguments (Desktop Entry Specification,
/// "The Exec key"): blanks separate arguments, `"…"` is one argument in which a backslash
/// keeps the character after it, and `%` begins a field code. No file or URL is being opened,
/// so `%f`, `%F`, `%u` and `%U` stand for nothing, as the deprecated codes do.
fn exec_words(exec: &str, fields: &Fields) -> Result<Vec<String>, String> {
    let mut words: Vec<String> = Vec::new();
    let mut word: Option<String> = None;
    let mut chars = exec.chars();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' | '\n' => words.extend(word.take()),
            '"' => {
                let quoted = word.get_or_insert_with(String::new);
                loop {
                    match chars.next() {
                        None => return Err("a quote is not closed".to_owned()),
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            None => return Err("a quote is not closed".to_owned()),
                            Some(escaped) => quoted.push(escaped),
                        },
                        Some(other) => quoted.push(other),
                    }
                }
            }
            '%' => match chars.next() {
                Some('%') => word.get_or_insert_with(String::new).push('%'),
                Some('c') => word.get_or_insert_with(String::new).push_str(fields.name),
                Some('k') => word.get_or_insert_with(String::new).push_str(fields.file),
                Some('i') => {
                    // Two arguments of its own, or none.
                    if let Some(icon) = fields.icon {
                        words.extend(word.take());
                        words.push("--icon".to_owned());
                        words.push(icon.to_owned());
                    }
                }
                Some('f' | 'F' | 'u' | 'U' | 'd' | 'D' | 'n' | 'N' | 'v' | 'm') => {}
                Some(other) => return Err(format!("unknown field code %{other}")),
                None => return Err("a lone % at the end".to_owned()),
            },
            other => word.get_or_insert_with(String::new).push(other),
        }
    }
    words.extend(word);
    if words.is_empty() {
        return Err("no program".to_owned());
    }
    Ok(words)
}

/// Whether `program` (a `TryExec`) is there to run: an absolute path that is an executable
/// file, or a name found in one of `path`'s directories.
pub fn installed(program: &str, path: Option<&OsStr>) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let executable = |file: &Path| {
        std::fs::metadata(file).is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
    };
    if program.contains('/') {
        return executable(Path::new(program));
    }
    path.is_some_and(|path| std::env::split_paths(path).any(|directory| executable(&directory.join(program))))
}

/// Whether and how the entry in `file` with contents `text` runs on the desktops `desktops`
/// (the names in `XDG_CURRENT_DESKTOP`); `installed` says whether a `TryExec` program is
/// there.
pub fn decide(file: &Path, text: &str, desktops: &[&str], installed: impl Fn(&str) -> bool) -> Result<Entry, Skip> {
    let keys = desktop_entry(text).ok_or(Skip::NotAnApplication)?;
    // The specification asks for `Type=Application`; a file without a type is not refused for
    // it, as hand-written entries leave it out and every other session runs them.
    if keys.get("Type").is_some_and(|kind| kind != "Application") {
        return Err(Skip::NotAnApplication);
    }
    if is_true(&keys, "Hidden") {
        return Err(Skip::Hidden);
    }
    if keys.get("X-GNOME-Autostart-enabled").is_some_and(|value| value == "false") {
        return Err(Skip::Disabled);
    }
    if let Some(only) = keys.get("OnlyShowIn") {
        if !list(only).any(|name| desktops.contains(&name)) {
            return Err(Skip::OnlyShowIn);
        }
    }
    if let Some(not) = keys.get("NotShowIn") {
        if list(not).any(|name| desktops.contains(&name)) {
            return Err(Skip::NotShowIn);
        }
    }
    if let Some(program) = keys.get("TryExec").filter(|program| !program.is_empty()) {
        if !installed(program) {
            return Err(Skip::TryExec(program.clone()));
        }
    }
    let file_name = file.file_name().and_then(OsStr::to_str).unwrap_or_default();
    let name = keys
        .get("Name")
        .filter(|name| !name.is_empty())
        .cloned()
        .unwrap_or_else(|| file_name.trim_end_matches(".desktop").to_owned());
    let exec = keys.get("Exec").ok_or_else(|| Skip::Exec("the entry has none".to_owned()))?;
    let fields = Fields {
        name: &name,
        icon: keys.get("Icon").map(String::as_str).filter(|icon| !icon.is_empty()),
        file: &file.to_string_lossy(),
    };
    let argv = exec_words(exec, &fields).map_err(Skip::Exec)?;
    Ok(Entry {
        name,
        argv,
        cwd: keys.get("Path").filter(|path| !path.is_empty()).map(PathBuf::from),
        terminal: is_true(&keys, "Terminal"),
    })
}

/// What the autostart directories hold, by file name and in the order of the names.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Found {
    /// The entries that run.
    pub run: Vec<(String, Entry)>,
    /// The ones that do not, and why.
    pub skipped: Vec<(String, Skip)>,
}

/// The entries of `directories` that run on `desktops`, and the ones that do not.
pub fn entries(directories: &[PathBuf], desktops: &[&str], installed: impl Fn(&str) -> bool) -> Found {
    let mut run = Vec::new();
    let mut skipped = Vec::new();
    for (name, file) in scan(directories) {
        let text = match std::fs::read_to_string(&file) {
            Ok(text) => text,
            Err(err) => {
                skipped.push((name, Skip::Exec(format!("cannot read {}: {err}", file.display()))));
                continue;
            }
        };
        match decide(&file, &text, desktops, &installed) {
            Ok(entry) => run.push((name, entry)),
            Err(skip) => skipped.push((name, skip)),
        }
    }
    Found { run, skipped }
}

/// The autostart directories of this process's environment ([`directories`]).
pub fn session_directories() -> Vec<PathBuf> {
    directories(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
        std::env::var_os("XDG_CONFIG_DIRS").as_deref(),
    )
}

/// What a session started from this environment would run: the entries' file names, and how
/// many entries it would leave alone. For `--check-config`; starts nothing.
pub fn preview() -> (Vec<String>, usize) {
    let desktop = current_desktop(std::env::var("XDG_CURRENT_DESKTOP").ok().as_deref());
    let desktops: Vec<&str> = desktop.split(':').filter(|name| !name.is_empty()).collect();
    let path = std::env::var_os("PATH");
    let Found { run, skipped } =
        entries(&session_directories(), &desktops, |program| installed(program, path.as_deref()));
    (run.into_iter().map(|(file, _)| file).collect(), skipped.len())
}

/// The line of `--check-config`: `enabled` is `[general] autostart`, the rest [`preview`]'s.
pub fn describe(enabled: bool, run: &[String], skipped: usize) -> String {
    if !enabled {
        return "off ([general] autostart = false)".to_owned();
    }
    let names = if run.is_empty() { "none".to_owned() } else { run.join(", ") };
    format!(
        "{} to run: {names}; {skipped} left alone (hidden, for other desktops, or not installed)",
        run.len()
    )
}

/// What is left of autostart to do.
#[derive(Debug, Default)]
pub struct Autostart {
    /// The entries run with the startup commands: set by a session on real hardware when
    /// `[general] autostart` is on, and taken when they have run.
    pub armed: bool,
}

impl Skarn {
    /// Starts the autostart entries, if this session is to ([`Autostart::armed`]): once.
    pub(crate) fn run_autostart(&mut self) {
        if !std::mem::take(&mut self.autostart.armed) {
            return;
        }
        self.run_autostart_from(&session_directories());
    }

    /// Starts the entries of `directories` that run on this desktop.
    pub(crate) fn run_autostart_from(&mut self, directories: &[PathBuf]) {
        let desktop = current_desktop(std::env::var("XDG_CURRENT_DESKTOP").ok().as_deref());
        let desktops: Vec<&str> = desktop.split(':').filter(|name| !name.is_empty()).collect();
        let path = std::env::var_os("PATH");
        let Found { run, skipped } = entries(directories, &desktops, |program| installed(program, path.as_deref()));
        for (file, skip) in &skipped {
            debug!(entry = file, "autostart: not run: {skip}");
        }
        info!(
            entries = run.len(),
            skipped = skipped.len(),
            "autostart: starting the session's programs"
        );
        let terminal = self.config.panel.launcher.terminal.argv();
        for (file, entry) in run {
            // Said, not prevented: the entry is the user's or the system's own choice, as a
            // `[general] startup` command is.
            if self.config.general.panel {
                if let Some(conflict) = crate::config::lint::startup_conflict(&entry.argv.join(" ")) {
                    warn!(entry = file, "autostart: beside the native panel, {}", conflict.explain());
                }
            }
            let argv = crate::panel::core::launch::exec_argv(&entry.argv, entry.terminal, &terminal);
            let command = Command::Argv(argv);
            match self.spawn_in(&command, entry.cwd.as_deref(), &[]) {
                Ok(pid) => info!(entry = file, name = entry.name, pid, "autostart: started"),
                Err(err) => warn!(entry = file, command = %command, "autostart: cannot start: {err}"),
            }
        }
    }
}

#[cfg(test)]
mod tests;
