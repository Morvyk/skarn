//! `skarn --check-config`'s report: what a config file sets, what the system has of what it
//! names, and what else it starts that the native panel would run beside (04 §1.7, contract A10).
//!
//! The report is built in two steps so that the formatting can be tested without the system it
//! describes: [`Facts::gather`] looks at the system (the font database, `PATH`, the helpers'
//! places, the PAM directories), which blocks and is the CLI's only, and [`report`] turns a
//! [`Config`] and those facts into lines.
//!
//! Nothing here is an error: a font that is not installed, a folder that does not exist or a
//! second bar in `[general] startup` are the system's state, which can change before the panel
//! ever runs, so they are annotations and `note:` lines and the exit status stays what parsing
//! said.

use std::path::{Path, PathBuf};

use skarn_ipc::{Action, BindValue};

use super::Config;
use crate::{
    effects::{
        config::{BlurSetting, EffectFields, PanelEffects, PanelGroup, PanelKind, PanelSel},
        rules::Rules,
    },
    helpers,
    lock::{self, LockConfig},
    panel::config::Calculator,
    pointer_binds,
    screenshot::config::PathEnv,
};

/// skarn-panel-helper's executable name and override variable (04 §3.4).
pub const PANEL_HELPER: (&str, &str) = ("skarn-panel-helper", "SKARN_PANEL_HELPER");
/// skarn-auth's executable name and override variable (04 §3.4).
pub const AUTH_HELPER: (&str, &str) = ("skarn-auth", "SKARN_AUTH_HELPER");

/// Where the system keeps PAM service files, the admin's before the vendor's: where skarn-auth
/// looks when `[lock] pam_config_dir` is unset (`auth/src/service.rs`, which Skarn does not link).
pub const PAM_SYSTEM_DIRS: [&str; 2] = ["/etc/pam.d", "/usr/lib/pam.d"];

/// What the system has of what a config names: everything [`report`] says that parsing cannot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Facts {
    /// `[panel] font`.
    pub font: FontCheck,
    /// The `qalc` the panel helper would run: `SKARN_PANEL_QALC`, else the first in `PATH`.
    pub qalc: Option<PathBuf>,
    /// `[panel.wallpaper] folder`, expanded.
    pub wallpaper_folder: FolderCheck,
    /// The helpers Skarn would start, found as the supervisor finds them.
    pub panel_helper: Option<PathBuf>,
    pub auth_helper: Option<PathBuf>,
    /// The PAM service file the lock would use.
    pub pam: PamFile,
    /// Why skarn-auth will refuse `[lock] pam_config_dir`, when it will.
    pub pam_config_dir_problem: Option<String>,
    /// Whether NetworkManager and BlueZ are installed, from their D-Bus service files (never a
    /// call to the bus, never a start: whether the daemons *run* is the popups' to say, 05 §3).
    pub network_manager: Installed,
    pub bluez: Installed,
    /// An adapter exists in `/sys/class/bluetooth`.
    pub bluetooth_adapter: bool,
    /// The XDG autostart entries a session would run (their file names), and how many it would
    /// leave alone ([`crate::autostart::preview`]).
    pub autostart: (Vec<String>, usize),
}

/// Whether a daemon the panel talks to is installed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Installed {
    Yes,
    No,
}

/// Where the system keeps the D-Bus service files of the daemons that own a system bus name.
pub const SYSTEM_SERVICE_DIRS: [&str; 2] = ["/usr/share/dbus-1/system-services", "/etc/dbus-1/system-services"];

/// Whether `[panel] font` is installed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FontCheck {
    /// `""` or a generic name (`monospace`, `sans-serif`, `serif`): fontconfig chooses.
    Generic,
    Installed,
    Missing,
}

/// What `[panel.wallpaper] folder` is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FolderCheck {
    Exists,
    Missing,
    NotADirectory,
}

/// The PAM service file the lock will use (contract A10, AUTH.1's order).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PamFile {
    /// In `pam_config_dir`, or the system's.
    Found(PathBuf),
    /// The development tree's `data/pam/<service>`: skarn-auth runs from a cargo target
    /// directory and the system has no file of that name.
    DevTree(PathBuf),
    /// The development tree's file, which skarn-auth will refuse (why).
    Refused(String),
    /// None: locking will be refused (contract A11).
    Missing,
}

impl Facts {
    /// Looks at the system for `cfg`. Blocks (the font database alone can take a second on a cold
    /// fontconfig cache): the CLI's only.
    pub fn gather(cfg: &Config, env: &PathEnv) -> Facts {
        let auth_helper = helpers::find_binary(AUTH_HELPER.0, AUTH_HELPER.1);
        // skarn-auth decides on its own canonical path: a symlinked tree is judged where it is.
        let auth_exe = auth_helper.as_deref().and_then(|path| path.canonicalize().ok());
        let system_dirs = PAM_SYSTEM_DIRS.map(Path::new);
        let user = rustix::process::getuid().as_raw();
        Facts {
            font: font_check(&cfg.panel.font),
            qalc: find_qalc(
                std::env::var_os("SKARN_PANEL_QALC").as_deref(),
                std::env::var_os("PATH").as_deref(),
            ),
            wallpaper_folder: folder_check(&cfg.panel.wallpaper.folder.expand(env)),
            panel_helper: helpers::find_binary(PANEL_HELPER.0, PANEL_HELPER.1),
            auth_helper,
            pam: pam_file(&cfg.lock, &system_dirs, auth_exe.as_deref(), user),
            pam_config_dir_problem: cfg.lock.pam_config_dir_problem(),
            network_manager: installed(&SYSTEM_SERVICE_DIRS.map(Path::new), "org.freedesktop.NetworkManager"),
            bluez: installed(&SYSTEM_SERVICE_DIRS.map(Path::new), "org.bluez"),
            bluetooth_adapter: std::fs::read_dir("/sys/class/bluetooth").is_ok_and(|mut dir| dir.next().is_some()),
            autostart: crate::autostart::preview(),
        }
    }
}

/// Whether one of `dirs` holds the D-Bus service file of bus name `name`.
fn installed(dirs: &[&Path], name: &str) -> Installed {
    if dirs.iter().any(|dir| dir.join(format!("{name}.service")).exists()) {
        Installed::Yes
    } else {
        Installed::No
    }
}

/// Whether `family` is installed, from cosmic-text's font database (what the panel draws with).
fn font_check(family: &str) -> FontCheck {
    let family = family.trim();
    if family.is_empty() || ["monospace", "sans-serif", "serif"].contains(&family) {
        return FontCheck::Generic;
    }
    let mut db = cosmic_text::fontdb::Database::new();
    db.load_system_fonts();
    let installed = db
        .faces()
        .any(|face| face.families.iter().any(|(name, _)| name.eq_ignore_ascii_case(family)));
    if installed {
        FontCheck::Installed
    } else {
        FontCheck::Missing
    }
}

/// The `qalc` the panel helper would run: `SKARN_PANEL_QALC` (`none`: none), else the first
/// executable `qalc` in `path`.
fn find_qalc(seam: Option<&std::ffi::OsStr>, path: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    match seam.filter(|seam| !seam.is_empty()) {
        Some(seam) if seam == "none" => None,
        Some(seam) => Some(PathBuf::from(seam)).filter(|path| is_executable(path)),
        None => std::env::split_paths(path?)
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join("qalc"))
            .find(|path| is_executable(path)),
    }
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

fn folder_check(folder: &Path) -> FolderCheck {
    match std::fs::metadata(folder) {
        Ok(meta) if meta.is_dir() => FolderCheck::Exists,
        Ok(_) => FolderCheck::NotADirectory,
        Err(_) => FolderCheck::Missing,
    }
}

/// The PAM service file skarn-auth will use for `lock` (contract A10, `auth/src/service.rs`):
/// `pam_config_dir`'s when it is set (a missing file there is never replaced by the system's),
/// else the first of `system_dirs`, else, when `auth_exe` (canonical) is a development tree's
/// `target/<profile>/skarn-auth`, the tree's `data/pam/`. `user` is who the directory must
/// belong to (or root). Blocks on the file system.
pub fn pam_file(lock: &LockConfig, system_dirs: &[&Path], auth_exe: Option<&Path>, user: u32) -> PamFile {
    let service = lock.pam_service.as_str();
    if let Some(dir) = &lock.pam_config_dir {
        let file = dir.resolve().join(service);
        return if file.exists() {
            PamFile::Found(file)
        } else {
            PamFile::Missing
        };
    }
    if let Some(file) = system_dirs
        .iter()
        .map(|dir| dir.join(service))
        .find(|file| file.exists())
    {
        return PamFile::Found(file);
    }
    let Some(dir) = auth_exe.and_then(dev_tree_pam_dir) else {
        return PamFile::Missing;
    };
    let file = dir.join(service);
    if !file.is_file() {
        return PamFile::Missing;
    }
    match lock::check_pam_config_dir(&dir, &lock.pam_service, user) {
        Ok(()) => PamFile::DevTree(file),
        Err(why) => PamFile::Refused(why),
    }
}

/// The development tree's `data/pam/` when `exe` is `<tree>/target/<profile>/skarn-auth` and
/// `<tree>/Cargo.toml` exists: skarn-auth's own rule (`auth/src/service.rs`), so that what this
/// says is what it will do.
fn dev_tree_pam_dir(exe: &Path) -> Option<PathBuf> {
    if exe.file_name()? != AUTH_HELPER.0 || !exe.is_absolute() {
        return None;
    }
    let profile = exe.parent()?;
    let target = profile.parent()?;
    if target.file_name()? != "target" || profile.file_name()? == "target" {
        return None;
    }
    let tree = target.parent()?;
    tree.join("Cargo.toml").is_file().then(|| tree.join("data").join("pam"))
}

/// `--check-config`'s report for `cfg`, read from `path`, one line each, without the trailing
/// newline: the summary, one line per table in the file's order (04 §1.7), the outputs and
/// binds, then the notes.
pub fn report(path: &Path, cfg: &Config, env: &PathEnv, facts: &Facts) -> Vec<String> {
    let (binds, switcher_binds) = super::compile_all_binds(cfg);
    let mut lines = vec![format!(
        "{}: OK ({} output entries, {} bindings)",
        path.display(),
        cfg.outputs.len(),
        binds.len() + switcher_binds.len()
    )];
    let env_vars: Vec<String> = cfg
        .general
        .env
        .iter()
        .map(|(name, value)| format!("{}={value:?}", name.as_str()))
        .collect();
    lines.push(format!(
        "  general: xwayland={} portal={} panel={} autostart={} export_environment={} chromium_prefer_qt6={} chromium_keyring={} fullscreen_unfocus={} gtk_button_layout={:?} priority={} linear_blending={} env=[{}]",
        cfg.general.xwayland,
        cfg.general.portal,
        cfg.general.panel,
        cfg.general.autostart,
        cfg.general.export_environment,
        cfg.general.chromium_prefer_qt6,
        cfg.general.chromium_keyring,
        cfg.general.fullscreen_unfocus.as_str(),
        cfg.general.gtk_button_layout.as_str(),
        cfg.general.priority.as_str(),
        cfg.general.linear_blending,
        env_vars.join(", ")
    ));
    lines.push(format!(
        "  keyboard: {}",
        super::keyboard::settings(&cfg.general).describe()
    ));
    lines.push(format!(
        "  input: accel_profile={} accel_speed={} natural_scroll={} left_handed={} scroll_factor={} virtual_devices={} input_method={} shortcuts_inhibit={} focus_follows_mouse={}",
        cfg.input.accel_profile.as_str(),
        cfg.input.speed(),
        cfg.input.natural_scroll,
        cfg.input.left_handed,
        super::devices::scroll_factor(cfg.input.scroll_factor),
        cfg.input.virtual_devices,
        cfg.input.input_method,
        cfg.input.shortcuts_inhibit,
        cfg.input.focus_follows_mouse
    ));
    let touchpad = &cfg.input.touchpad;
    lines.push(format!(
        "  touchpad: tap={} natural_scroll={} disable_while_typing={} accel_profile={} accel_speed={} scroll_factor={}; devices with their own settings: [{}]",
        touchpad.tap,
        touchpad.natural_scroll,
        touchpad.disable_while_typing,
        touchpad.accel_profile.as_str(),
        super::devices::speed(touchpad.accel_speed),
        super::devices::scroll_factor(touchpad.scroll_factor),
        cfg.input.devices.keys().map(String::as_str).collect::<Vec<_>>().join(", ")
    ));
    lines.push(format!(
        "  touchscreen: enabled={} output={}; tablet: output={} left_handed={}",
        cfg.input.touchscreen.enabled,
        cfg.input.touchscreen.output.as_deref().unwrap_or("(the built-in panel)"),
        cfg.input.tablet.output.as_deref().unwrap_or("(the first)"),
        cfg.input.tablet.left_handed
    ));
    lines.push(format!(
        "  capture: clients={} indicator={} indicator_previews={}",
        cfg.capture.clients.as_str(),
        cfg.capture.indicator,
        cfg.capture.indicator_previews
    ));
    lines.push(format!("  workspaces: {}", cfg.workspaces.describe()));
    lines.push(format!("  ipc: {}", cfg.ipc.describe()));
    lines.push(format!("  screenshot: {}", cfg.screenshot.describe()));
    lines.push(format!("  switcher: {}", cfg.switcher.describe()));
    lines.push(format!("  snap: {}", cfg.snap.describe()));
    lines.push(format!("  night_light: {}", cfg.night_light.describe(cfg)));
    lines.push(format!("  lid: {}", cfg.lid.describe()));
    lines.push(format!(
        "  autostart: {}",
        crate::autostart::describe(cfg.general.autostart, &facts.autostart.0, facts.autostart.1)
    ));
    lines.push(format!("  shadows: {}", cfg.shadows.describe()));
    let panel_effects = &cfg.panel.effects;
    lines.push(format!("  blur: {}", cfg.blur.describe()));
    for line in Rules::from_config(cfg, panel_effects).describe() {
        lines.push(format!("  {line}"));
    }
    for line in panel_lines(cfg, env, facts) {
        lines.push(format!("  {line}"));
    }
    let found = |path: &Option<PathBuf>| {
        path.as_ref()
            .map_or_else(|| "NOT FOUND".to_owned(), |p| p.display().to_string())
    };
    lines.push(format!(
        "  panel helpers: {}={} {}={}",
        PANEL_HELPER.0,
        found(&facts.panel_helper),
        AUTH_HELPER.0,
        found(&facts.auth_helper)
    ));
    lines.push(format!("  idle: {}", cfg.idle.describe()));
    let pam = match &facts.pam {
        PamFile::Found(file) => file.display().to_string(),
        PamFile::DevTree(file) => format!("{}, the development tree's", file.display()),
        PamFile::Refused(why) => format!("the development tree's, refused: {why}"),
        PamFile::Missing => "missing: locking will be refused".to_owned(),
    };
    let lock_line = cfg.lock.describe();
    // The last match: `recovery`, before it, is a command that could spell anything.
    let needle = format!(" pam_service={} ", cfg.lock.pam_service);
    lines.push(format!(
        "  lock: {}",
        annotate_last(&lock_line, needle.trim_end(), &pam)
    ));
    // What skarn-auth would refuse is a note, not an error: the directory is the system's state,
    // which can change before the lock is ever used.
    if let Some(problem) = &facts.pam_config_dir_problem {
        lines.push(format!("  note: [lock] pam_config_dir: {problem}"));
    }
    let deco = &cfg.decorations;
    lines.push(format!(
        "  decorations: titlebar_height={} border_width={} resize_handle_width={} corner_radius={} font={:?} font_size={} bold={} icon_theme={:?}",
        deco.titlebar_height,
        deco.border_width,
        deco.resize_handle_width,
        deco.corner_radius,
        deco.font,
        deco.font_size,
        deco.bold,
        deco.icon_theme
    ));
    lines.push(format!("  decorations colours: {}", deco.describe_colours()));
    for (name, output) in &cfg.outputs {
        lines.push(format!(
            "  output {name}: enabled={} mode={:?} position={:?} scale={:?} transform={:?} hdr={:?} sdr_white={} sdr_transfer={:?} sdr_saturation={} vrr={} tearing={} mirror={:?} icc_profile={:?} brightness={}",
            output.enabled,
            output.mode,
            output.position,
            output.scale,
            output.transform,
            output.hdr,
            output.sdr_white,
            output.sdr_transfer,
            output.sdr_saturation,
            output.vrr,
            output.tearing,
            output.mirror,
            output.icc_profile,
            output.brightness
        ));
    }
    lines.push(format!("  binds: default_binds={}", cfg.general.default_binds));
    for bind in binds.iter().chain(&switcher_binds) {
        let flags = [
            (bind.repeat, " repeat"),
            (bind.on_release, " on=release"),
            (bind.locked, " when-locked"),
            (bind.inhibited, " when-inhibited"),
        ]
        .iter()
        .filter_map(|(on, name)| on.then_some(*name))
        .collect::<String>();
        let (chord, origin) = (bind.chord().describe(), bind.origin.as_str());
        lines.push(format!("  bind {chord} -> {}{flags} ({origin})", bind.action));
    }
    for bind in pointer_binds::compile_pointer_binds(cfg) {
        let (chord, origin) = (bind.chord.describe(), bind.origin.as_str());
        lines.push(format!("  bind {chord} -> {} ({origin})", bind.action.name()));
    }
    for bind in crate::gestures::compile_trigger_binds(cfg) {
        let (chord, origin) = (bind.chord.describe(), bind.origin.as_str());
        let repeat = if bind.repeat { " repeat" } else { "" };
        lines.push(format!("  bind {chord} -> {}{repeat} ({origin})", bind.action));
    }
    let switcher_notes = crate::switcher::notes(cfg);
    for note in notes(cfg)
        .into_iter()
        .chain(effect_notes(cfg, panel_effects))
        .chain(switcher_notes)
    {
        lines.push(format!("  note: {note}"));
    }
    lines
}

/// `[panel]`'s lines ([`crate::panel::config::PanelConfig::describe`]) with what the system has:
/// the font, `qalc` and the wallpaper folder.
fn panel_lines(cfg: &Config, env: &PathEnv, facts: &Facts) -> Vec<String> {
    let panel = &cfg.panel;
    let mut lines = panel.describe(cfg.general.panel, env);
    let font = match facts.font {
        FontCheck::Generic => "fontconfig's choice",
        FontCheck::Installed => "installed",
        FontCheck::Missing => "not installed: falls back to monospace; the panel's glyph icons need a Nerd Font",
    };
    let qalc = |missing: &str| {
        facts
            .qalc
            .as_ref()
            .map_or_else(|| format!("not found: {missing}"), |path| path.display().to_string())
    };
    let calculator = match panel.launcher.calculator {
        Calculator::Auto => Some(qalc("the built-in calculator answers")),
        Calculator::Qalc => Some(qalc("the launcher has no calculator")),
        Calculator::Builtin | Calculator::Off => None,
    };
    let folder = match facts.wallpaper_folder {
        FolderCheck::Exists => "exists",
        FolderCheck::Missing => "missing",
        FolderCheck::NotADirectory => "not a directory",
    };
    for line in &mut lines {
        if line.starts_with("panel: ") {
            *line = annotate(line, &format!("font={:?}", panel.font), font);
        } else if line.starts_with("panel.launcher: ") {
            if let Some(calculator) = &calculator {
                *line = annotate(
                    line,
                    &format!("calculator={}", panel.launcher.calculator.as_str()),
                    calculator,
                );
            }
        } else if line.starts_with("panel.wallpaper: ") {
            let needle = format!("folder={}", panel.wallpaper.folder.expand(env).display());
            *line = annotate(line, &needle, folder);
        } else if line.starts_with("panel.network: ") && panel.network.enable {
            // A daemon that is installed but not running is the popup's message, not a finding:
            // the check never asks the bus (05 §3).
            if facts.network_manager == Installed::No {
                *line = annotate(
                    line,
                    "enable=true",
                    "NetworkManager is not installed: the popup says so and offers the command",
                );
            }
        } else if line.starts_with("panel.bluetooth: ") && panel.bluetooth.enable {
            let note = match (facts.bluez, facts.bluetooth_adapter) {
                (Installed::No, _) => Some("BlueZ is not installed: the popup says so and offers the command"),
                (Installed::Yes, false) => Some("no Bluetooth adapter found: show_in_bar = \"auto\" hides the button"),
                (Installed::Yes, true) => None,
            };
            if let Some(note) = note {
                *line = annotate(line, "enable=true", note);
            }
        }
    }
    lines
}

/// `line` with ` (note)` after the first `needle`, or at its end when there is none.
fn annotate(line: &str, needle: &str, note: &str) -> String {
    insert_at(line, line.find(needle).map(|at| at + needle.len()), note)
}

/// `line` with ` (note)` after the last `needle`, or at its end when there is none.
fn annotate_last(line: &str, needle: &str, note: &str) -> String {
    insert_at(line, line.rfind(needle).map(|at| at + needle.len()), note)
}

fn insert_at(line: &str, at: Option<usize>, note: &str) -> String {
    let at = at.unwrap_or(line.len());
    format!("{} ({note}){}", &line[..at], &line[at..])
}

/// A program `[general] startup` runs that the native panel would run beside (04 §1.7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Conflict {
    /// The Quickshell port (`qs`, `quickshell`).
    Quickshell,
    Bar,
    Notifications,
    PolkitAgent,
    ClipboardHistory,
    IdleDaemon,
    WallpaperSetter,
}

impl Conflict {
    /// What the note says of it.
    pub fn explain(self) -> &'static str {
        match self {
            Conflict::Quickshell => {
                "the native panel claims the notification, tray and polkit names first; a second panel and lock \
                 would run beside it (docs/PANEL.md \"Moving from the Quickshell port\")"
            }
            Conflict::Bar => "another bar: both reserve space at the bottom",
            Conflict::Notifications => "another notification daemon: it will find org.freedesktop.Notifications taken",
            Conflict::PolkitAgent => "another polkit agent: the first to register wins",
            Conflict::ClipboardHistory => "a clipboard history: the panel keeps its own",
            Conflict::IdleDaemon => {
                "an idle daemon: [idle] lock_after and screen_off_after already lock and turn the screens off"
            }
            Conflict::WallpaperSetter => "a wallpaper setter: the panel draws the wallpaper under the background layer",
        }
    }
}

/// What `command` (a `[general] startup` entry, run through `sh -c`) starts that the panel does
/// itself, judged by its program: the first word after an `env` and `VAR=value` assignments (and
/// an `exec`), by its file name. Only that word: `sh -c 'waybar'` is not looked into.
pub fn startup_conflict(command: &str) -> Option<Conflict> {
    let mut words = command
        .split_whitespace()
        .skip_while(|word| *word == "env" || *word == "exec" || is_assignment(word));
    let program = words.next()?;
    let program = program.rsplit('/').next().unwrap_or(program);
    let conflict = match program {
        "qs" | "quickshell" => Conflict::Quickshell,
        "waybar" | "ironbar" | "eww" | "ags" | "nwg-panel" => Conflict::Bar,
        "mako" | "dunst" | "swaync" | "fnott" | "notification-daemon" => Conflict::Notifications,
        "hyprpolkitagent"
        | "polkit-gnome-authentication-agent-1"
        | "lxqt-policykit-agent"
        | "polkit-kde-authentication-agent-1" => Conflict::PolkitAgent,
        "cliphist" | "clipman" => Conflict::ClipboardHistory,
        // `wl-paste` alone pastes once; `--watch` (`-w`) is what a clipboard history runs.
        "wl-paste" if words.any(|word| word == "--watch" || word == "-w") => Conflict::ClipboardHistory,
        "swayidle" | "hypridle" => Conflict::IdleDaemon,
        // swww's own daemon is what starts it at login; `swww img` only talks to it.
        "swaybg" | "hyprpaper" | "swww" | "swww-daemon" | "wpaperd" => Conflict::WallpaperSetter,
        _ => return None,
    };
    Some(conflict)
}

/// `NAME=value`, as a shell or `env` reads it before the program.
fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty()
            && !name.starts_with(|c: char| c.is_ascii_digit())
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// `--check-config`'s notes on what else `cfg` runs beside the native panel, and on the panel's
/// default binds its `[binds]` overrides: none with the panel off, whose config is only checked.
/// Never errors; the exit status does not change.
pub fn notes(cfg: &Config) -> Vec<String> {
    if !cfg.general.panel {
        return Vec::new();
    }
    let mut notes: Vec<String> = cfg
        .general
        .startup
        .iter()
        .filter_map(|command| {
            let conflict = startup_conflict(command)?;
            Some(format!("[general] startup runs {command:?}: {}", conflict.explain()))
        })
        .collect();
    if cfg.lock.recovery.is_some() {
        notes.push(
            "[lock] recovery only concerns lock screens of your own (ext-session-lock clients): the panel's \
             lock screen is part of Skarn"
                .to_owned(),
        );
    }
    notes.extend(panel_chord_notes(cfg));
    notes
}

/// One rule of the effect tables as the notes see it.
struct RuleView {
    /// `window_rule 2 (line 40)`.
    name: String,
    table: &'static str,
    effects: EffectFields,
    /// A `[[window_rule]]` that says how a window opens (`open_*`): it is not idle even without
    /// an effect.
    opens: bool,
    /// No match field and no `exclude`: it applies to every subject.
    catch_all: bool,
    /// A `[[panel_rule]]` that names the group `all` (which has the lock screen in it).
    names_all: bool,
    /// A `[[panel_rule]]`: whether it can reach the bar (painted with `panel_background`) and
    /// whether it can reach a surface painted with `panel_popup_background`.
    panel_reach: (bool, bool),
}

/// Whether a surface of `kind` is painted with `panel_background` and not with
/// `panel_popup_background`: the bar. The lock screen (no blur) is not a popup either.
fn reach_bar(kind: PanelKind) -> bool {
    matches!(kind, PanelKind::Bar | PanelKind::Lock)
}

/// What a `[panel.effects]` table reaches, as [`RuleView::panel_reach`]: a group or `all` by its
/// members.
fn table_reach(name: &str) -> (bool, bool) {
    match PanelSel::parse(name) {
        Ok(sel) => (
            sel.contains(PanelKind::Bar),
            PanelKind::NAMED.iter().any(|&kind| !reach_bar(kind) && sel.contains(kind)),
        ),
        Err(_) => (false, false),
    }
}

fn rule_views(cfg: &Config) -> Vec<RuleView> {
    fn name(table: &str, index: usize, line: u32) -> String {
        if line == 0 {
            format!("{table} {}", index + 1)
        } else {
            format!("{table} {} (line {line})", index + 1)
        }
    }
    let mut views = Vec::new();
    for (at, rule) in cfg.window_rule.iter().enumerate() {
        views.push(RuleView {
            name: name("window_rule", at, rule.line.0),
            table: "window_rule",
            effects: rule.effects(),
            opens: !rule.opening().is_empty(),
            catch_all: rule.matcher().is_empty() && rule.exclude.is_none(),
            names_all: false,
            panel_reach: (false, false),
        });
    }
    for (at, rule) in cfg.layer_rule.iter().enumerate() {
        views.push(RuleView {
            name: name("layer_rule", at, rule.line.0),
            table: "layer_rule",
            effects: rule.effects(),
            opens: false,
            catch_all: rule.matcher().is_empty() && rule.exclude.is_none(),
            names_all: false,
            panel_reach: (false, false),
        });
    }
    for (at, rule) in cfg.panel_rule.iter().enumerate() {
        views.push(RuleView {
            name: name("panel_rule", at, rule.line.0),
            table: "panel_rule",
            effects: rule.effects(),
            opens: false,
            catch_all: rule.matcher().is_empty() && rule.exclude.is_none(),
            names_all: rule
                .kind
                .as_ref()
                .is_some_and(|kind| kind.any(|sel| *sel == PanelSel::Group(PanelGroup::All))),
            panel_reach: match &rule.kind {
                None => (true, true),
                Some(kinds) => (
                    kinds.any(|sel| sel.contains(PanelKind::Bar)),
                    kinds.any(|sel| PanelKind::NAMED.iter().any(|&kind| !reach_bar(kind) && sel.contains(kind))),
                ),
            },
        });
    }
    views
}

/// The physical-pixel reach of a blur of `passes` levels at the largest offset the plan allows
/// (`o = 4`, contract §4.3's `R(P, o)`), which no larger `size` can exceed: the `size` where a blur
/// saturates is this divided by the scale. EFX.2's `BlurPlan` owns the exact plan; this mirrors its
/// offset clamp so that the note needs no renderer crate.
fn saturation_px(passes: u32) -> f32 {
    4.5 * (3.0 * 2f32.powi(passes as i32) - 5.0) + 1.0
}

/// The most levels a target radius in physical pixels can use (`R(p, 0.5) <= target`, at least 1).
fn levels_needed(target_px: f32, cap: u32) -> u32 {
    (1..=cap)
        .rev()
        .find(|&levels| 3.0 * 2f32.powi(levels as i32) - 4.0 <= target_px)
        .unwrap_or(1)
}

/// `--check-config`'s notes on the effect tables (contract EFX §8.2): rules that do nothing or
/// cannot do what they say, and blur parameters the plan cannot honour. Never errors. Everything
/// here is read from the configuration alone; `panel_effects` is `[panel.effects]`.
pub fn effect_notes(cfg: &Config, panel_effects: &PanelEffects) -> Vec<String> {
    let mut notes = Vec::new();
    // The largest configured output scale: the most demanding for what a size can reach.
    let scale = cfg
        .outputs
        .values()
        .filter_map(|output| output.scale)
        .fold(1.0f64, f64::max) as f32;
    let at_scale = if scale == 1.0 {
        String::new()
    } else {
        format!(" at scale {scale}")
    };
    let reach = |who: &str, size: Option<f32>, passes: Option<u32>, explicit_passes: bool| -> Option<String> {
        let (size, passes) = (size.unwrap_or(cfg.blur.size), passes.unwrap_or(cfg.blur.passes));
        let limit = saturation_px(passes) / scale;
        if size > limit {
            Some(format!(
                "{who}: size {size} is more than {passes} passes reach{at_scale}: it will saturate at {} px{}",
                limit.floor(),
                if passes < 6 { " (raise the passes for more)" } else { "" }
            ))
        } else if explicit_passes && passes > levels_needed(size * scale, passes) {
            Some(format!(
                "{who}: size {size} needs at most {} passes{at_scale}: blur_passes = {passes} is a ceiling and \
                 changes nothing here",
                levels_needed(size * scale, passes)
            ))
        } else {
            None
        }
    };
    notes.extend(reach("[blur]", None, None, false));
    let views = rule_views(cfg);
    for view in &views {
        let fx = &view.effects;
        if fx.is_empty() && !view.opens {
            notes.push(format!("{} sets no effect", view.name));
            continue;
        }
        if !cfg.blur.enabled && fx.sets_blur() && fx.blur != Some(BlurSetting::Off) {
            notes.push(format!(
                "{} sets blur, but [blur] enabled = false: nothing is blurred",
                view.name
            ));
        }
        if fx.blur_size.is_some() || fx.blur_passes.is_some() {
            notes.extend(reach(&view.name, fx.blur_size, fx.blur_passes, fx.blur_passes.is_some()));
        }
        if view.names_all && fx.blur == Some(BlurSetting::On) {
            notes.push(format!(
                "{} turns blur on for kind \"all\", which skips the lock screen: nothing is drawn behind it",
                view.name
            ));
        }
    }
    // Panel surfaces are drawn over their blur, so an opaque panel colour hides it: the bar's
    // `panel_background`, the popups' `panel_popup_background`.
    let (bar_hides, popup_hides) = (
        cfg.decorations.panel_background.a >= 240,
        cfg.decorations.panel_popup_background.a >= 240,
    );
    let blurs = |fx: &EffectFields| fx.blur == Some(BlurSetting::On);
    let mut blurring: Vec<(String, (bool, bool))> = views
        .iter()
        .filter(|view| view.table == "panel_rule" && blurs(&view.effects))
        .map(|view| (view.name.clone(), view.panel_reach))
        .collect();
    blurring.extend(
        panel_effects
            .tables()
            .into_iter()
            .filter(|(_, fields)| blurs(&fields.effects()))
            .map(|(name, _)| (format!("[panel.effects.{name}]"), table_reach(name))),
    );
    for (who, (bar, popups)) in &blurring {
        if *bar && bar_hides {
            notes.push(format!(
                "{who} blurs panel surfaces, but [decorations] panel_background is at least 94% opaque: the panel \
                 is drawn over the blur: lower panel_background's alpha to show it"
            ));
        } else if *popups && popup_hides {
            notes.push(format!(
                "{who} blurs panel surfaces, but [decorations] panel_popup_background is at least 94% opaque: the \
                 popups are drawn over the blur: lower panel_popup_background's alpha to show it"
            ));
        }
    }
    // The popups' background is held at 90 % unless a `[panel.effects]` table blurs them, and
    // even then at 40 % (`PanelTheme::from_config`): a rule does not lift the clamp.
    let popup_alpha = cfg.decorations.panel_popup_background.a;
    let percent = (u32::from(popup_alpha) * 100 + 127) / 255;
    let table_lifts = panel_effects
        .tables()
        .into_iter()
        .any(|(name, fields)| blurs(&fields.effects()) && table_reach(name).1);
    if popup_alpha < 230 && !table_lifts {
        for (who, (_, popups)) in blurring.iter().filter(|(who, _)| who.starts_with("panel_rule")) {
            if *popups {
                notes.push(format!(
                    "{who} blurs popups, but panel_popup_background ({percent}% opaque) is held at 90%: only a \
                     [panel.effects] table with blur = true lowers that to 40%, a [[panel_rule]] does not"
                ));
            }
        }
    } else if table_lifts && popup_alpha < 102 {
        notes.push(format!(
            "[decorations] panel_popup_background ({percent}% opaque) is held at 40% while [panel.effects] blurs popups"
        ));
    }
    // The tables of `[panel.effects]` are checked like the rules' fields.
    for (name, fields) in panel_effects.tables() {
        let fx = fields.effects();
        if !cfg.blur.enabled && fx.sets_blur() && fx.blur != Some(BlurSetting::Off) {
            notes.push(format!(
                "[panel.effects.{name}] sets blur, but [blur] enabled = false: nothing is blurred"
            ));
        }
        if fx.blur_size.is_some() || fx.blur_passes.is_some() {
            let who = format!("[panel.effects.{name}]");
            notes.extend(reach(&who, fx.blur_size, fx.blur_passes, fx.blur_passes.is_some()));
        }
    }
    if panel_effects.all.blur == Some(BlurSetting::On) {
        notes.push(
            "[panel.effects.all] turns blur on, which skips the lock screen: nothing is drawn behind it".to_owned(),
        );
    }
    // A rule for every subject after a rule that set the same field replaces the earlier value
    // everywhere, which is rarely meant.
    for (at, later) in views.iter().enumerate().filter(|(_, view)| view.catch_all) {
        let set = later.effects.set_names();
        for earlier in views[..at].iter().filter(|earlier| earlier.table == later.table) {
            let shared: Vec<&str> = earlier
                .effects
                .set_names()
                .into_iter()
                .filter(|name| set.contains(name))
                .collect();
            if !shared.is_empty() {
                notes.push(format!(
                    "{} matches everything and replaces {} of {}",
                    later.name,
                    shared.join(", "),
                    earlier.name
                ));
            }
        }
    }
    notes
}

/// A note for each `[binds]` entry on a chord of the panel's default layer (S2 A5), which it
/// replaces or, with "none", removes: read from the table [`super::compile_binds`] merges, so the
/// two cannot disagree. Nothing without the default layers (`default_binds = false`).
fn panel_chord_notes(cfg: &Config) -> Vec<String> {
    if !cfg.general.default_binds {
        return Vec::new();
    }
    let layer: Vec<(String, &str, &Action)> = super::panel_default_bind_table()
        .iter()
        .filter_map(|(chord, value)| match value {
            BindValue::Bind { action, .. } => {
                Some((super::parse_chord(chord).ok()?.canonical(), chord.as_str(), action))
            }
            BindValue::Unbind => None,
        })
        .collect();
    cfg.binds
        .iter()
        .filter_map(|(chord, value)| {
            let canonical = super::parse_chord(chord).ok()?.canonical();
            let (_, default_chord, default) = layer.iter().find(|(bound, ..)| *bound == canonical)?;
            let what = match value {
                BindValue::Unbind => "removes",
                BindValue::Bind { .. } => "replaces",
            };
            Some(format!(
                "[binds] {chord:?} {what} the panel's default {default_chord} = {default}; delete the entry to \
                 use the panel's"
            ))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::parse;

    fn panel_on(extra: &str) -> Config {
        parse(&format!("[general]\npanel = true\n{extra}")).unwrap()
    }

    fn facts() -> Facts {
        Facts {
            font: FontCheck::Installed,
            qalc: Some("/usr/bin/qalc".into()),
            wallpaper_folder: FolderCheck::Exists,
            panel_helper: Some("/usr/lib/skarn/skarn-panel-helper".into()),
            auth_helper: None,
            pam: PamFile::Found("/etc/pam.d/skarn-lock".into()),
            pam_config_dir_problem: None,
            network_manager: Installed::Yes,
            bluez: Installed::Yes,
            bluetooth_adapter: true,
            autostart: (vec!["nm-applet.desktop".into(), "chat.desktop".into()], 3),
        }
    }

    fn env() -> PathEnv {
        PathEnv {
            home: "/home/u".into(),
            pictures: "/home/u/Pictures".into(),
            state: "/home/u/.local/state".into(),
            data: "/home/u/.local/share".into(),
            cache: "/home/u/.cache".into(),
        }
    }

    /// A fresh directory under the system's temp directory, removed first if a run left it.
    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("skarn-test-lint-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn each_conflict_row_matches_its_programs() {
        let rows: [(Conflict, &[&str]); 7] = [
            (
                Conflict::Quickshell,
                &[
                    "qs -c skarn",
                    "quickshell",
                    "env FOO=1 qs -c skarn",
                    "/usr/bin/qs -c skarn",
                ],
            ),
            (
                Conflict::Bar,
                &[
                    "waybar",
                    "ironbar",
                    "eww daemon",
                    "ags run",
                    "nwg-panel",
                    "exec waybar -c x",
                ],
            ),
            (
                Conflict::Notifications,
                &["mako", "dunst", "swaync", "fnott", "notification-daemon"],
            ),
            (
                Conflict::PolkitAgent,
                &[
                    "hyprpolkitagent",
                    "/usr/lib/polkit-gnome/polkit-gnome-authentication-agent-1",
                    "lxqt-policykit-agent",
                    "polkit-kde-authentication-agent-1",
                ],
            ),
            (
                Conflict::ClipboardHistory,
                &[
                    "wl-paste --watch cliphist store",
                    "wl-paste --type text -w cliphist store",
                    "cliphist",
                    "clipman",
                ],
            ),
            (Conflict::IdleDaemon, &["swayidle -w", "hypridle"]),
            (
                Conflict::WallpaperSetter,
                &["swaybg -i x.png", "hyprpaper", "swww init", "swww-daemon", "wpaperd"],
            ),
        ];
        for (conflict, commands) in rows {
            for command in commands {
                assert_eq!(startup_conflict(command), Some(conflict), "{command}");
            }
        }
        for command in [
            "sh -c 'waybar'",
            "wl-paste",
            "kitty",
            "",
            "env",
            "FOO=1",
            "qsx",
            "env FOO=1 kitty",
            "wayba",
        ] {
            assert_eq!(startup_conflict(command), None, "{command:?}");
        }
        assert_eq!(startup_conflict("A=1 B=2 waybar"), Some(Conflict::Bar));
    }

    #[test]
    fn notes_only_with_the_panel_on() {
        let startup = "startup = [\"env FOO=1 qs -c skarn\", \"mako\", \"sh -c 'waybar'\", \"kitty\"]\n";
        let on = panel_on(startup);
        let notes = notes(&on);
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert!(notes[0].starts_with("[general] startup runs \"env FOO=1 qs -c skarn\": the native panel"));
        assert!(notes[1].contains("org.freedesktop.Notifications taken"));

        let off = parse(&format!(
            "[general]\npanel = false\n{startup}[lock]\nrecovery = \"swaylock\"\n"
        ))
        .unwrap();
        assert!(super::notes(&off).is_empty());

        let recovery = parse("[general]\npanel = true\n[lock]\nrecovery = \"swaylock\"\n").unwrap();
        let notes = super::notes(&recovery);
        assert_eq!(notes.len(), 1);
        assert!(notes[0].starts_with("[lock] recovery"));
    }

    #[test]
    fn a_bind_over_a_panel_chord_is_noted_only_with_the_panel_on() {
        let binds = "[binds]\n\"Super+W\" = { spawn = \"rofi -show drun\" }\n\"super+c\" = \"none\"\n\
                     \"Super+D\" = { spawn = \"fuzzel\" }\n";
        let on = panel_on(binds);
        let notes = notes(&on);
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert!(
            notes[0]
                .starts_with("[binds] \"Super+W\" replaces the panel's default Super+W = {\"panel-toggle\":"),
            "{}",
            notes[0]
        );
        assert_eq!(
            notes[1],
            "[binds] \"super+c\" removes the panel's default Super+C = {\"panel-toggle\":{\"popup\":\"clipboard\",\"output\":\"focused\"}}; \
             delete the entry to use the panel's"
        );
        // report() prints them last.
        let lines = report(Path::new("config.toml"), &on, &env(), &facts());
        assert_eq!(lines.last().unwrap(), &format!("  note: {}", notes[1]));

        // Nothing with the panel off, or without the default layers the entries would override.
        let off = parse(&format!("[general]\npanel = false\n{binds}")).unwrap();
        assert!(super::notes(&off).is_empty());
        let bare = parse(&format!("[general]\npanel = true\ndefault_binds = false\n{binds}")).unwrap();
        assert!(super::notes(&bare).is_empty());
    }

    #[test]
    fn the_example_has_one_line_per_table_in_order() {
        let config = parse(include_str!("../../config.example.toml")).unwrap();
        let lines = report(Path::new("config.example.toml"), &config, &env(), &facts());
        let tables = [
            "general",
            "keyboard",
            "input",
            "capture",
            "workspaces",
            "ipc",
            "screenshot",
            "switcher",
            "snap",
            "night_light",
            "lid",
            "autostart",
            "blur",
            "window_rules",
            "layer_rules",
            "panel_rules",
            "panel effects",
            "panel",
            "panel.launcher",
            "panel.weather",
            "panel.notifications",
            "panel.clipboard",
            "panel.wallpaper",
            "panel.mixer",
            "panel.tray",
            "panel.system_monitor",
            "panel helpers",
            "idle",
            "lock",
            "decorations",
            "decorations colours",
        ];
        let found: Vec<&str> = lines
            .iter()
            .filter_map(|line| line.strip_prefix("  ")?.split_once(": ").map(|(name, _)| name))
            .filter(|name| tables.contains(name))
            .collect();
        assert_eq!(found, tables);
        assert!(lines[0].starts_with("config.example.toml: OK ("));
        assert!(!lines.iter().any(|line| line.contains("note:")), "{lines:#?}");
        // The panel is on in the example, as by default.
        let panel = lines.iter().find(|line| line.starts_with("  panel: ")).unwrap();
        assert!(panel.starts_with("  panel: position="), "{panel}");
    }

    #[test]
    fn the_report_has_the_switcher_line_and_notes_a_chord_the_user_keeps() {
        let lines = report(Path::new("c"), &parse("").unwrap(), &env(), &facts());
        assert!(lines.iter().any(|line| line
            == "  switcher: enabled=true forward=\"Alt+Tab\" backward=\"Alt+Shift+Tab\" delay_ms=150 \
                scope=workspace include_minimized=true columns_max=auto show_titles=true"));
        assert!(lines.iter().any(|line| line.starts_with("  bind Alt+Tab -> ") && line.ends_with("(default)")));

        let config = parse("[binds]\n\"Alt+Tab\" = { spawn = \"rofi\" }\n[switcher]\ncolumns_max = 3\n").unwrap();
        let lines = report(Path::new("c"), &config, &env(), &facts());
        assert!(lines.iter().any(|line| line.contains("columns_max=3")));
        let note = lines.iter().find(|line| line.contains("note: [switcher] forward")).unwrap();
        assert!(note.contains("[binds] binds it to"), "{note}");
    }

    #[test]
    fn annotations_follow_their_keys() {
        let config = panel_on("[panel.wallpaper]\nfolder = \"/w p\"\n");
        let line = |lines: &[String], table: &str| {
            let prefix = format!("  {table}: ");
            lines.iter().find(|line| line.starts_with(&prefix)).unwrap().clone()
        };
        let lines = report(Path::new("c"), &config, &env(), &facts());
        assert!(line(&lines, "panel").contains("font=\"JetBrainsMono Nerd Font\" (installed) font_size=13"));
        assert!(line(&lines, "panel.launcher").contains("calculator=auto (/usr/bin/qalc) currency_rates"));
        assert!(line(&lines, "panel.wallpaper").contains("folder=/w p (exists) fill=cover"));
        assert_eq!(
            line(&lines, "panel helpers"),
            "  panel helpers: skarn-panel-helper=/usr/lib/skarn/skarn-panel-helper skarn-auth=NOT FOUND"
        );
        assert!(line(&lines, "lock").contains(" pam_service=skarn-lock (/etc/pam.d/skarn-lock) pam_config_dir=unset"));

        let facts = Facts {
            font: FontCheck::Missing,
            qalc: None,
            wallpaper_folder: FolderCheck::Missing,
            pam: PamFile::Missing,
            ..facts()
        };
        let lines = report(Path::new("c"), &config, &env(), &facts);
        assert!(line(&lines, "panel").contains("(not installed: falls back to monospace;"));
        assert!(line(&lines, "panel.launcher").contains("calculator=auto (not found: the built-in calculator answers)"));
        assert!(line(&lines, "panel.wallpaper").contains("folder=/w p (missing) fill"));
        assert!(line(&lines, "lock").contains("pam_service=skarn-lock (missing: locking will be refused) "));

        // No calculator lookup to report for the built-in one or none.
        let builtin = panel_on("[panel.launcher]\ncalculator = \"builtin\"\n");
        let lines = report(Path::new("c"), &builtin, &env(), &facts);
        assert!(line(&lines, "panel.launcher").contains("calculator=builtin currency_rates"));
    }

    /// `--check-config` says what the system lacks for the two network widgets, as a note on the
    /// table's line and never an error; a daemon that is merely not running is not looked for.
    #[test]
    fn the_network_and_bluetooth_lines_say_what_is_missing() {
        let config = panel_on("");
        let line = |lines: &[String], table: &str| {
            let prefix = format!("  {table}: ");
            lines.iter().find(|line| line.starts_with(&prefix)).unwrap().clone()
        };
        let lines = report(Path::new("c"), &config, &env(), &facts());
        assert_eq!(
            line(&lines, "panel.network"),
            "  panel.network: enable=true show_in_bar=auto scan_seconds=10 agent=true settings_command=\"\""
        );
        assert!(line(&lines, "panel.bluetooth").starts_with("  panel.bluetooth: enable=true show_in_bar=auto agent=true"));
        assert!(!line(&lines, "panel.bluetooth").contains("not installed"));

        let bare = Facts {
            network_manager: Installed::No,
            bluez: Installed::No,
            bluetooth_adapter: false,
            ..facts()
        };
        let lines = report(Path::new("c"), &config, &env(), &bare);
        assert!(line(&lines, "panel.network").contains("enable=true (NetworkManager is not installed"));
        assert!(line(&lines, "panel.bluetooth").contains("enable=true (BlueZ is not installed"));
        let no_adapter = Facts {
            bluetooth_adapter: false,
            ..facts()
        };
        let lines = report(Path::new("c"), &config, &env(), &no_adapter);
        assert!(line(&lines, "panel.bluetooth").contains("(no Bluetooth adapter found"));

        // Switched off: nothing is looked for, nothing said.
        let off = panel_on("[panel.network]\nenable = false\n[panel.bluetooth]\nenable = false\n");
        let lines = report(Path::new("c"), &off, &env(), &bare);
        assert!(!line(&lines, "panel.network").contains("not installed"));
        assert!(!line(&lines, "panel.bluetooth").contains("not installed"));
    }

    #[test]
    fn a_daemon_is_installed_when_one_of_the_service_directories_has_its_file() {
        let dir = temp("services");
        std::fs::create_dir_all(&dir).unwrap();
        let empty = temp("services-empty");
        std::fs::create_dir_all(&empty).unwrap();
        std::fs::write(dir.join("org.bluez.service"), "[D-BUS Service]\n").unwrap();
        assert_eq!(installed(&[empty.as_path(), dir.as_path()], "org.bluez"), Installed::Yes);
        assert_eq!(installed(&[empty.as_path(), dir.as_path()], "org.freedesktop.NetworkManager"), Installed::No);
        assert_eq!(installed(&[], "org.bluez"), Installed::No);
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::remove_dir_all(&empty).unwrap();
    }

    #[test]
    fn a_recovery_command_does_not_move_the_pam_annotation() {
        let config = parse("[lock]\nrecovery = \"echo pam_service=skarn-lock x\"\n").unwrap();
        let lines = report(Path::new("c"), &config, &env(), &facts());
        let lock = lines.iter().find(|line| line.starts_with("  lock: ")).unwrap();
        assert!(lock.contains("recovery=\"echo pam_service=skarn-lock x\" pam_service=skarn-lock (/etc/pam.d/"));
    }

    #[test]
    fn pam_file_follows_skarn_auths_order() {
        let root = temp("pam");
        let user = rustix::process::getuid().as_raw();
        let etc = root.join("etc");
        let vendor = root.join("vendor");
        std::fs::create_dir_all(&etc).unwrap();
        std::fs::create_dir_all(&vendor).unwrap();
        let dirs = [etc.as_path(), vendor.as_path()];
        let lock = LockConfig::default();

        // A development tree laid out as `cargo build --workspace` leaves it.
        let tree = root.join("tree");
        let exe = tree.join("target/debug/skarn-auth");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::create_dir_all(tree.join("data/pam")).unwrap();
        std::fs::write(&exe, "").unwrap();
        std::fs::write(tree.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(tree.join("data/pam/skarn-lock"), "auth required pam_unix.so\n").unwrap();
        let dev = tree.join("data/pam/skarn-lock");
        assert_eq!(pam_file(&lock, &dirs, Some(&exe), user), PamFile::DevTree(dev.clone()));
        assert_eq!(pam_file(&lock, &dirs, None, user), PamFile::Missing);
        // Not a target directory, or no Cargo.toml: an installed skarn-auth never falls back.
        let elsewhere = tree.join("bin/skarn-auth");
        assert_eq!(pam_file(&lock, &dirs, Some(&elsewhere), user), PamFile::Missing);
        std::fs::remove_file(tree.join("Cargo.toml")).unwrap();
        assert_eq!(pam_file(&lock, &dirs, Some(&exe), user), PamFile::Missing);
        std::fs::write(tree.join("Cargo.toml"), "[workspace]\n").unwrap();
        // A tree anyone may write to is refused, as skarn-auth refuses it.
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(tree.join("data/pam"), std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(matches!(pam_file(&lock, &dirs, Some(&exe), user), PamFile::Refused(why) if why.contains("may write")));
        std::fs::set_permissions(tree.join("data/pam"), std::fs::Permissions::from_mode(0o755)).unwrap();

        // The system's files come first, the admin's before the vendor's.
        std::fs::write(vendor.join("skarn-lock"), "").unwrap();
        assert_eq!(
            pam_file(&lock, &dirs, Some(&exe), user),
            PamFile::Found(vendor.join("skarn-lock"))
        );
        std::fs::write(etc.join("skarn-lock"), "").unwrap();
        assert_eq!(
            pam_file(&lock, &dirs, Some(&exe), user),
            PamFile::Found(etc.join("skarn-lock"))
        );

        // pam_config_dir replaces them all, even when it has no file.
        let own = root.join("own");
        std::fs::create_dir_all(&own).unwrap();
        let config = parse(&format!("[lock]\npam_config_dir = {:?}\n", own.display().to_string())).unwrap();
        assert_eq!(pam_file(&config.lock, &dirs, Some(&exe), user), PamFile::Missing);
        std::fs::write(own.join("skarn-lock"), "").unwrap();
        assert_eq!(
            pam_file(&config.lock, &dirs, Some(&exe), user),
            PamFile::Found(own.join("skarn-lock"))
        );

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn qalc_is_the_seam_or_the_first_in_path() {
        let root = temp("qalc");
        let (a, b) = (root.join("a"), root.join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        use std::os::unix::fs::PermissionsExt;
        let exec = |path: &Path| {
            std::fs::write(path, "").unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        // Not executable in `a`: skipped.
        std::fs::write(a.join("qalc"), "").unwrap();
        exec(&b.join("qalc"));
        let path = std::env::join_paths([&a, &b]).unwrap();
        assert_eq!(find_qalc(None, Some(&path)), Some(b.join("qalc")));
        assert_eq!(find_qalc(Some("none".as_ref()), Some(&path)), None);
        assert_eq!(find_qalc(Some(b.join("qalc").as_os_str()), None), Some(b.join("qalc")));
        assert_eq!(find_qalc(Some(a.join("qalc").as_os_str()), Some(&path)), None);
        assert_eq!(find_qalc(None, None), None);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn generic_fonts_are_not_looked_up() {
        for family in ["", " ", "monospace", "sans-serif", "serif"] {
            assert_eq!(font_check(family), FontCheck::Generic, "{family:?}");
        }
    }

    /// The lines of `text` the report prints for the effect tables (`blur:` to `panel effects:`).
    fn effect_lines(text: &str) -> Vec<String> {
        let config = parse(text).unwrap();
        let lines = report(Path::new("c.toml"), &config, &env(), &facts());
        let start = lines.iter().position(|line| line.starts_with("  blur: ")).unwrap();
        let end = lines.iter().position(|line| line.starts_with("  panel effects: ")).unwrap();
        lines[start..=end].to_vec()
    }

    fn effect_notes_of(text: &str) -> Vec<String> {
        let cfg = parse(text).unwrap();
        effect_notes(&cfg, &cfg.panel.effects)
    }

    #[test]
    fn the_report_shows_the_effect_tables_after_screenshot() {
        let example = effect_lines(include_str!("../../config.example.toml"));
        assert_eq!(
            example,
            [
                "  blur: enabled=true size=12 passes=3 noise=0.0117 brightness=0.8172 contrast=0.8916 vibrancy=0.1696 \
                 vibrancy_darkness=0 xray=false client_requests=true",
                "  window_rules: 0",
                "  layer_rules: 0",
                "  panel_rules: 0",
                "  panel effects: -",
            ]
        );
        let text = "[blur]\nsize = 20\n\n[[window_rule]]\napp_id = \"kitty\"\nopacity = 0.92\nopacity_inactive = 0.85\n\
                    blur = true\nblur_size = 6\n\n[[layer_rule]]\nnamespace = \"rofi\"\nlayer = \"overlay\"\n\
                    blur = true\nblur_size = 20\nopacity = 0.95\n\n[[panel_rule]]\nkind = [\"toast\", \"tooltip\"]\n\
                    output = \"DP-1\"\nopacity = 0.9\n";
        let lines = effect_lines(text);
        assert_eq!(lines[0].split(' ').nth(4), Some("size=20"));
        assert_eq!(
            &lines[1..],
            [
                "  window_rules: 1",
                "    window_rule 1 (line 4): app_id=^(?:kitty)$ -> opacity=0.92 opacity_inactive=0.85 blur=on blur_size=6",
                "  layer_rules: 1",
                "    layer_rule 1 (line 11): namespace=^(?:rofi)$ layer=[overlay] -> opacity=0.95 blur=on blur_size=20",
                "  panel_rules: 1",
                "    panel_rule 1 (line 18): kind=[toast, tooltip] output=^(?:DP-1)$ -> opacity=0.9",
                "  panel effects: -",
            ]
        );
    }

    #[test]
    fn the_examples_commented_rules_parse_and_lint_clean() {
        let example = include_str!("../../config.example.toml");
        // Uncomment what follows the rules' prose: the recipes.
        let start = example.find("# A translucent terminal, frosted:").unwrap();
        let (head, recipes) = example.split_at(start);
        // The "More recipes" after them repeat tables and are checked one block at a time
        // (`effects::config::tests::the_recipes_parse`).
        let recipes = recipes.split("# More recipes").next().unwrap();
        let uncommented: String = recipes
            .lines()
            .map(|line| match line.strip_prefix("# ") {
                Some(rest) if rest.starts_with('[') || rest.contains(" = ") => format!("{rest}\n"),
                _ => format!("{line}\n"),
            })
            .collect();
        let text = format!("{head}{uncommented}");
        let config = parse(&text).unwrap();
        assert_eq!((config.window_rule.len(), config.layer_rule.len(), config.panel_rule.len()), (4, 2, 1));
        let lines = report(Path::new("config.example.toml"), &config, &env(), &facts());
        assert!(!lines.iter().any(|line| line.contains("note:")), "{lines:#?}");
        assert!(lines.iter().any(|line| line == "  window_rules: 4"));
        // The first recipe is on its own line of the file, which the report names.
        let line_of_first = text.lines().position(|line| line == "[[window_rule]]").unwrap() + 1;
        assert!(lines.iter().any(|line| line.starts_with(&format!("    window_rule 1 (line {line_of_first}): app_id=^(?:kitty)$ -> "))), "{lines:#?}");
    }

    #[test]
    fn a_rule_that_sets_nothing_is_noted() {
        let notes = effect_notes_of("[[window_rule]]\napp_id = \"a\"\n\n[[layer_rule]]\nnamespace = \"b\"\nopacity = 0.9\n");
        assert_eq!(notes, ["window_rule 1 (line 1) sets no effect"]);
        // A rule that only says how a window opens does something.
        let notes = effect_notes_of("[[window_rule]]\napp_id = \"a\"\nopen_workspace = 3\n");
        assert_eq!(notes, [] as [&str; 0]);
    }

    #[test]
    fn blur_rules_with_blur_disabled_are_noted() {
        let text = "[blur]\nenabled = false\n[[window_rule]]\nblur = true\n[[window_rule]]\nblur = false\n\
                    [[window_rule]]\nopacity = 0.9\n[[layer_rule]]\nblur_size = 5\n";
        assert_eq!(
            effect_notes_of(text).into_iter().filter(|note| note.contains("enabled = false")).collect::<Vec<_>>(),
            [
                "window_rule 1 (line 3) sets blur, but [blur] enabled = false: nothing is blurred",
                "layer_rule 1 (line 9) sets blur, but [blur] enabled = false: nothing is blurred",
            ]
        );
    }

    #[test]
    fn sizes_beyond_the_passes_and_passes_beyond_the_size_are_noted() {
        // Three passes reach (4.5 * 19 + 1) = 86.5 physical pixels.
        let notes = effect_notes_of("[[window_rule]]\napp_id = \"a\"\nblur_size = 100\n[[window_rule]]\napp_id = \"b\"\nblur_size = 80\n");
        assert_eq!(
            notes,
            ["window_rule 1 (line 1): size 100 is more than 3 passes reach: it will saturate at 86 px (raise the passes for more)"]
        );
        // The scale shrinks the reach in logical pixels.
        let notes = effect_notes_of("[outputs.\"DP-1\"]\nscale = 2\n[[window_rule]]\nblur_size = 50\n");
        assert_eq!(
            notes,
            ["window_rule 1 (line 3): size 50 is more than 3 passes reach at scale 2: it will saturate at 43 px (raise the passes for more)"]
        );
        let notes = effect_notes_of("[[window_rule]]\napp_id = \"a\"\nblur_size = 6\nblur_passes = 4\n[[window_rule]]\napp_id = \"b\"\nblur_size = 9\nblur_passes = 2\n");
        assert_eq!(notes, ["window_rule 1 (line 1): size 6 needs at most 1 passes: blur_passes = 4 is a ceiling and changes nothing here"]);
        // The default `[blur]` (size 12, passes 3) is not noted: passes are a ceiling.
        assert!(effect_notes_of("").is_empty());
        let notes = effect_notes_of("[blur]\nsize = 128\npasses = 1\n");
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].starts_with("[blur]: size 128 is more than 1 passes reach: it will saturate at 5 px"), "{notes:?}");
    }

    #[test]
    fn an_opaque_panel_colour_hides_panel_blur() {
        let text = "[[panel_rule]]\nkind = \"bar\"\nblur = true\n";
        let notes = effect_notes_of(text);
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].starts_with("panel_rule 1 (line 1) blurs panel surfaces, but [decorations] panel_background is at least 94% opaque"), "{notes:?}");
        assert!(notes[0].ends_with("lower panel_background's alpha to show it"));
        assert!(effect_notes_of(&format!("[decorations]\npanel_background = \"#202326c0\"\n{text}")).is_empty());
        assert!(effect_notes_of(&format!("[decorations]\npanel_background = \"#202326ef\"\n{text}")).is_empty());
        let edge = effect_notes_of(&format!("[decorations]\npanel_background = \"#202326f0\"\n{text}"));
        assert_eq!(edge.len(), 1);
        // Opacity alone has nothing to hide, and `[panel.effects]` is read the same way.
        assert!(effect_notes_of("[[panel_rule]]\nkind = \"bar\"\nopacity = 0.9\n").is_empty());
        let effects: PanelEffects = toml::from_str("[bar]\nblur = true\n[all]\nblur = true\n").unwrap();
        let notes = effect_notes(&parse("").unwrap(), &effects);
        assert_eq!(notes.len(), 3, "{notes:?}");
        assert!(notes.iter().any(|note| note.starts_with("[panel.effects.bar] blurs panel surfaces")));
        assert!(notes.iter().any(|note| note.starts_with("[panel.effects.all] blurs panel surfaces")));
        assert!(notes.iter().any(|note| note == "[panel.effects.all] turns blur on, which skips the lock screen: nothing is drawn behind it"));
    }

    #[test]
    fn a_panel_rule_for_all_with_blur_skips_the_lock_screen() {
        let text = "[decorations]\npanel_background = \"#20232680\"\npanel_popup_background = \"#202326e6\"\n[[panel_rule]]\nkind = [\"all\"]\nblur = true\n\
                    [[panel_rule]]\nkind = \"popups\"\nblur = true\n";
        assert_eq!(
            effect_notes_of(text),
            ["panel_rule 1 (line 4) turns blur on for kind \"all\", which skips the lock screen: nothing is drawn behind it"]
        );
    }

    #[test]
    fn a_catch_all_after_a_specific_rule_is_noted() {
        let text = "[[window_rule]]\napp_id = \"a\"\nopacity = 0.8\nblur = true\n\
                    [[window_rule]]\napp_id = \"b\"\nopacity = 0.7\n\
                    [[window_rule]]\nopacity = 0.9\nblur_size = 4\n\
                    [[layer_rule]]\nopacity = 0.5\n";
        assert_eq!(
            effect_notes_of(text),
            [
                "window_rule 3 (line 8) matches everything and replaces opacity of window_rule 1 (line 1)",
                "window_rule 3 (line 8) matches everything and replaces opacity of window_rule 2 (line 5)",
            ]
        );
        // With an `exclude` or a match field the rule is not for everyone; before the rule is fine.
        assert!(effect_notes_of("[[window_rule]]\nopacity = 0.9\n[[window_rule]]\napp_id = \"a\"\nopacity = 0.8\n").is_empty());
        assert!(effect_notes_of("[[window_rule]]\nopacity = 0.8\n[[window_rule]]\nexclude = { app_id = \"a\" }\nopacity = 0.9\n").is_empty());
    }

    #[test]
    fn panel_effects_come_from_the_panel_table_in_the_report() {
        let lines = effect_lines("[panel.effects.bar]\nblur = true\nblur_size = 30\nblur_xray = true\n[panel.effects.popups]\nblur = true\n");
        assert_eq!(
            lines.last().map(String::as_str),
            Some("  panel effects: popups(blur=on) bar(blur=on blur_size=30 blur_xray=on)")
        );
        assert_eq!(effect_lines("").last().map(String::as_str), Some("  panel effects: -"));
    }

    #[test]
    fn popup_blur_is_checked_against_the_popup_background() {
        let decorations = |bar: &str, popup: &str| {
            format!("[decorations]\npanel_background = \"{bar}\"\npanel_popup_background = \"{popup}\"\n")
        };
        // A popup table over an opaque popup background: the popups hide it; the bar's colour
        // is not what matters to it.
        let text = format!("{}[panel.effects.popups]\nblur = true\n", decorations("#202326b8", "#202326f5"));
        let notes = effect_notes_of(&text);
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].starts_with("[panel.effects.popups] blurs panel surfaces, but [decorations] panel_popup_background is at least 94% opaque"), "{notes:?}");
        assert!(effect_notes_of(&format!("{}[panel.effects.popups]\nblur = true\n", decorations("#202326f5", "#202326c0"))).is_empty());
        // And the other way round for the bar.
        let notes = effect_notes_of(&format!("{}[panel.effects.bar]\nblur = true\n", decorations("#202326f5", "#202326c0")));
        assert!(notes[0].contains("panel_background is at least 94% opaque"), "{notes:?}");
        assert!(effect_notes_of(&format!("{}[panel.effects.bar]\nblur = true\n", decorations("#202326b8", "#202326f5"))).is_empty());
    }

    #[test]
    fn the_popup_clamp_is_explained_where_a_rule_cannot_lift_it() {
        let colours = "[decorations]\npanel_background = \"#202326b8\"\npanel_popup_background = \"#20232680\"\n";
        // A rule for popups does not lift the 90 % floor.
        let notes = effect_notes_of(&format!("{colours}[[panel_rule]]\nkind = \"popups\"\nblur = true\n"));
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].starts_with("panel_rule 1 (line 4) blurs popups, but panel_popup_background (50% opaque) is held at 90%"), "{notes:?}");
        // A table does, to 40 %; below that the floor holds.
        assert!(effect_notes_of(&format!("{colours}[panel.effects.popups]\nblur = true\n")).is_empty());
        let dim = "[decorations]\npanel_popup_background = \"#20232630\"\n[panel.effects.menus]\nblur = true\n";
        let notes = effect_notes_of(dim);
        assert_eq!(notes, ["[decorations] panel_popup_background (19% opaque) is held at 40% while [panel.effects] blurs popups"]);
        // A rule for the bar only has nothing to lift.
        assert!(effect_notes_of(&format!("{colours}[[panel_rule]]\nkind = \"bar\"\nblur = true\n")).is_empty());
    }

    #[test]
    fn panel_effect_tables_get_the_blur_notes_of_the_rules() {
        let colours = "[decorations]\npanel_background = \"#202326b8\"\npanel_popup_background = \"#202326b8\"\n";
        let notes = effect_notes_of(&format!("{colours}[panel.effects.bar]\nblur = true\nblur_size = 100\n"));
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].starts_with("[panel.effects.bar]: size 100 is more than 3 passes reach"), "{notes:?}");
        let notes = effect_notes_of(&format!("{colours}[blur]\nenabled = false\n[panel.effects.popups]\nblur = true\n[panel.effects.bar]\nblur = false\n"));
        assert_eq!(notes, ["[panel.effects.popups] sets blur, but [blur] enabled = false: nothing is blurred"]);
    }
}
