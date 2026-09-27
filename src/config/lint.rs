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
}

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
        }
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
    let binds = super::compile_binds(cfg);
    let mut lines = vec![format!(
        "{}: OK ({} output entries, {} bindings)",
        path.display(),
        cfg.outputs.len(),
        binds.len()
    )];
    let env_vars: Vec<String> = cfg
        .general
        .env
        .iter()
        .map(|(name, value)| format!("{}={value:?}", name.as_str()))
        .collect();
    lines.push(format!(
        "  general: xwayland={} portal={} panel={} export_environment={} chromium_prefer_qt6={} env=[{}]",
        cfg.general.xwayland,
        cfg.general.portal,
        cfg.general.panel,
        cfg.general.export_environment,
        cfg.general.chromium_prefer_qt6,
        env_vars.join(", ")
    ));
    lines.push(format!(
        "  keyboard: {}",
        super::keyboard::settings(&cfg.general).describe()
    ));
    lines.push(format!(
        "  input: accel_profile={} accel_speed={} virtual_devices={} shortcuts_inhibit={} focus_follows_mouse={}",
        cfg.input.accel_profile.as_str(),
        cfg.input.speed(),
        cfg.input.virtual_devices,
        cfg.input.shortcuts_inhibit,
        cfg.input.focus_follows_mouse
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
            "  output {name}: enabled={} mode={:?} position={:?} scale={:?} transform={:?} hdr={:?} sdr_white={} sdr_transfer={:?} vrr={}",
            output.enabled,
            output.mode,
            output.position,
            output.scale,
            output.transform,
            output.hdr,
            output.sdr_white,
            output.sdr_transfer,
            output.vrr
        ));
    }
    lines.push(format!("  binds: default_binds={}", cfg.general.default_binds));
    for bind in &binds {
        let flags = [
            (bind.repeat, " repeat"),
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
    for note in notes(cfg) {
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
        let binds = "[binds]\n\"Super+Space\" = { spawn = \"rofi -show drun\" }\n\"super+l\" = \"none\"\n\
                     \"Super+D\" = { spawn = \"fuzzel\" }\n";
        let on = panel_on(binds);
        let notes = notes(&on);
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert!(
            notes[0]
                .starts_with("[binds] \"Super+Space\" replaces the panel's default Super+Space = {\"panel-toggle\":"),
            "{}",
            notes[0]
        );
        assert_eq!(
            notes[1],
            "[binds] \"super+l\" removes the panel's default Super+L = {\"lock\":{}}; delete the entry to use \
             the panel's"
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
        // The panel is off in the example: said, and its keys listed all the same.
        let panel = lines.iter().find(|line| line.starts_with("  panel: ")).unwrap();
        assert!(panel.starts_with("  panel: off (the [panel] keys apply when panel = true) "));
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
}
