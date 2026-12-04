//! `[screenshot]`: where screenshots go, what a bind's screenshot delivers, how HDR content is
//! brought to SDR, OCR, and the editor's palette (03 §14.1, contract A18, A19).
//!
//! The table is [`crate::config::Config::screenshot`]. Every check is a serde error, so a bad value
//! fails the whole file with its line and column, as an unknown key does: the path template is a
//! `try_from` newtype ([`PathTemplate`]) whose strftime items and expansion are checked when the
//! file is parsed, not when the first screenshot is saved. A reload applies to the next screenshot
//! only; an open editor keeps the snapshot it started with.
//!
//! The bind action is not here: it is `skarn_ipc::Action::Screenshot` (contract A1, A17), parsed
//! with every other action by `[binds]`.

use std::{
    ffi::OsStr,
    fmt::{self, Write as _},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use chrono::{format::StrftimeItems, DateTime, Local};
use serde::{de, Deserialize, Deserializer, Serialize};

use crate::{color::HdrToSdr, decor::image::Rgba};

/// `[screenshot] path` when the config does not set one (contract A19).
pub const DEFAULT_PATH: &str = "$XDG_PICTURES_DIR/Screenshots/Screenshot_%Y%m%d_%H%M%S.png";

/// The directories a template may name: `~`/`$HOME` and `$XDG_PICTURES_DIR`, and in the panel's
/// paths ([`crate::panel::config::ConfigPath`], 04 §1.2.1) also `$XDG_STATE_HOME`,
/// `$XDG_DATA_HOME` and `$XDG_CACHE_HOME`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathEnv {
    pub home: PathBuf,
    pub pictures: PathBuf,
    pub state: PathBuf,
    pub data: PathBuf,
    pub cache: PathBuf,
}

impl PathEnv {
    /// The running user's directories: `dirs::home_dir` (else `/`), and `dirs::picture_dir` (from
    /// `user-dirs.dirs`) or else `$HOME/Pictures`, as the file chooser finds them; the base
    /// directories from `dirs`, else the base directory specification's defaults under `$HOME`.
    pub fn current() -> PathEnv {
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"));
        let pictures = dirs::picture_dir().unwrap_or_else(|| home.join("Pictures"));
        let state = dirs::state_dir().unwrap_or_else(|| home.join(".local/state"));
        let data = dirs::data_dir().unwrap_or_else(|| home.join(".local/share"));
        let cache = dirs::cache_dir().unwrap_or_else(|| home.join(".cache"));
        PathEnv {
            home,
            pictures,
            state,
            data,
            cache,
        }
    }

    /// A fixed environment for checking templates while the file is parsed, so whether a config
    /// parses does not depend on who parses it.
    pub(crate) fn sample() -> PathEnv {
        PathEnv {
            home: PathBuf::from("/home/user"),
            pictures: PathBuf::from("/home/user/Pictures"),
            state: PathBuf::from("/home/user/.local/state"),
            data: PathBuf::from("/home/user/.local/share"),
            cache: PathBuf::from("/home/user/.cache"),
        }
    }

    /// The directory a variable piece stands for; `None` for text.
    pub(crate) fn dir(&self, piece: &Piece<'_>) -> Option<&Path> {
        match piece {
            Piece::Text(_) => None,
            Piece::Home => Some(&self.home),
            Piece::Pictures => Some(&self.pictures),
            Piece::State => Some(&self.state),
            Piece::Data => Some(&self.data),
            Piece::Cache => Some(&self.cache),
        }
    }
}

/// One piece of a template: text (with strftime items, in a screenshot path), or a directory
/// spliced in verbatim.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Piece<'a> {
    Text(&'a str),
    Home,
    Pictures,
    State,
    Data,
    Cache,
}

/// Which variables [`pieces`] expands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Variables {
    /// `$HOME` and `$XDG_PICTURES_DIR`: the screenshot path, as S1 documents it.
    Pictures,
    /// Those and `$XDG_STATE_HOME`, `$XDG_DATA_HOME` and `$XDG_CACHE_HOME`: the panel's paths.
    BaseDirs,
}

/// Splits a template into pieces. A leading `~/` is `$HOME/`; `$HOME`, `${HOME}`,
/// `$XDG_PICTURES_DIR` and `${XDG_PICTURES_DIR}` are expanded anywhere, and with
/// [`Variables::BaseDirs`] the three base directories too. Any other `$NAME` is an error rather
/// than left as it is: a misspelt variable would otherwise make a directory named after it.
pub(crate) fn pieces(template: &str, variables: Variables) -> Result<Vec<Piece<'_>>, String> {
    let mut pieces = Vec::new();
    let mut rest = template;
    if let Some(after) = rest.strip_prefix("~/") {
        pieces.push(Piece::Home);
        pieces.push(Piece::Text("/"));
        rest = after;
    }
    while let Some(dollar) = rest.find('$') {
        if dollar > 0 {
            pieces.push(Piece::Text(&rest[..dollar]));
        }
        let after = &rest[dollar + 1..];
        let (name, tail) = if let Some(braced) = after.strip_prefix('{') {
            let close = braced
                .find('}')
                .ok_or_else(|| format!("{template:?}: \"${{\" without a closing \"}}\""))?;
            (&braced[..close], &braced[close + 1..])
        } else {
            let end = after
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(after.len());
            (&after[..end], &after[end..])
        };
        let base_dirs = variables == Variables::BaseDirs;
        pieces.push(match name {
            "HOME" => Piece::Home,
            "XDG_PICTURES_DIR" => Piece::Pictures,
            "XDG_STATE_HOME" if base_dirs => Piece::State,
            "XDG_DATA_HOME" if base_dirs => Piece::Data,
            "XDG_CACHE_HOME" if base_dirs => Piece::Cache,
            _ if base_dirs => {
                return Err(format!(
                    "{template:?}: unknown variable \"${name}\" (only $HOME, $XDG_PICTURES_DIR, $XDG_STATE_HOME, \
                     $XDG_DATA_HOME and $XDG_CACHE_HOME are expanded)"
                ))
            }
            _ => {
                return Err(format!(
                    "{template:?}: unknown variable \"${name}\" (only $HOME and $XDG_PICTURES_DIR are expanded)"
                ))
            }
        });
        rest = tail;
    }
    if !rest.is_empty() {
        pieces.push(Piece::Text(rest));
    }
    Ok(pieces)
}

/// `[screenshot] path`: a file name template (03 §10). Checked when the config is parsed: its
/// variables are known, its strftime items parse (`%Q` does not), and for a sample date it
/// expands to an absolute path ending in `.png` (in any case). Items that produce `/` (`%D`) make
/// subdirectories.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "String")]
pub struct PathTemplate(String);

impl PathTemplate {
    /// The template as written.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Expands `~`/`$HOME`/`$XDG_PICTURES_DIR` from `env` and formats the strftime items for `time`,
    /// in the local time zone. The directories are spliced in after formatting, so a `%` in a
    /// directory name is kept as it is.
    pub fn render(&self, time: &DateTime<Local>, env: &PathEnv) -> Result<PathBuf, String> {
        let mut out = String::new();
        for piece in pieces(&self.0, Variables::Pictures)? {
            match piece {
                Piece::Home | Piece::Pictures | Piece::State | Piece::Data | Piece::Cache => {
                    out.push_str(&env.dir(&piece).unwrap_or(Path::new("")).to_string_lossy())
                }
                Piece::Text(text) => {
                    let items = StrftimeItems::new(text)
                        .parse()
                        .map_err(|err| format!("{:?}: {err} in {text:?}", self.0))?;
                    write!(out, "{}", time.format_with_items(items.iter()))
                        .map_err(|_| format!("{:?}: cannot format {text:?}", self.0))?;
                }
            }
        }
        Ok(PathBuf::from(out))
    }
}

impl Default for PathTemplate {
    fn default() -> Self {
        PathTemplate(DEFAULT_PATH.to_owned())
    }
}

impl TryFrom<String> for PathTemplate {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        if text.is_empty() {
            return Err("the screenshot path is empty".into());
        }
        let template = PathTemplate(text);
        // Any fixed instant does: only the shape of the result is checked.
        let sample = DateTime::from_timestamp(1_790_000_000, 0)
            .expect("a valid timestamp")
            .with_timezone(&Local);
        let path = template.render(&sample, &PathEnv::sample())?;
        if !path.is_absolute() {
            return Err(format!(
                "{:?} is not an absolute path (start it with /, ~/, $HOME or $XDG_PICTURES_DIR)",
                template.0
            ));
        }
        let png = path
            .extension()
            .and_then(OsStr::to_str)
            .is_some_and(|ext| ext.eq_ignore_ascii_case("png"));
        if !png {
            return Err(format!(
                "{:?} does not end in .png (screenshots are saved as PNG)",
                template.0
            ));
        }
        Ok(template)
    }
}

impl fmt::Display for PathTemplate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// `[screenshot] tone_mapping`: how HDR-tagged surfaces are brought to SDR in stills (contract
/// A18). SDR surfaces come out bit-exact either way.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ToneMapping {
    /// Identity below the knee, a smooth roll-off above it bringing the content's peak to white.
    #[default]
    Rolloff,
    /// Reference white to 1.0, everything brighter clipped, as the display and captures do.
    Clip,
}

impl ToneMapping {
    /// The config spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            ToneMapping::Rolloff => "rolloff",
            ToneMapping::Clip => "clip",
        }
    }
}

/// `[screenshot] png_compression`: the saved file's (the clipboard's is always fast).
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum PngCompression {
    Fast,
    #[default]
    Balanced,
    High,
}

impl PngCompression {
    /// The config spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            PngCompression::Fast => "fast",
            PngCompression::Balanced => "balanced",
            PngCompression::High => "high",
        }
    }
}

/// `[screenshot] window_snap`: whether window snap selects a window with Skarn's decoration.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum WindowSnap {
    #[default]
    Frame,
    Client,
}

impl WindowSnap {
    /// The config spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            WindowSnap::Frame => "frame",
            WindowSnap::Client => "client",
        }
    }
}

/// `[screenshot] ocr_language`: tesseract's `-l`, languages of `[A-Za-z0-9_]+` joined by `+`
/// (`eng`, `eng+swe`). Checked because it becomes an argument of a spawned program.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "String")]
pub struct OcrLanguage(String);

impl OcrLanguage {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for OcrLanguage {
    fn default() -> Self {
        OcrLanguage("eng".into())
    }
}

impl TryFrom<String> for OcrLanguage {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        let valid = text
            .split('+')
            .all(|lang| !lang.is_empty() && lang.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'));
        if valid {
            Ok(OcrLanguage(text))
        } else {
            Err(format!(
                "{text:?} is not a tesseract language list (names of letters, digits and _ joined by +, like \"eng+swe\")"
            ))
        }
    }
}

/// `[screenshot]`.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct ScreenshotConfig {
    /// Where saved screenshots go ([`PathTemplate`]).
    pub path: PathTemplate,
    /// Done (Enter, ✓) and a bind's screenshot save the PNG.
    pub save: bool,
    /// Done and a bind's screenshot copy the image.
    pub clipboard: bool,
    /// A bind's screenshot, and every editor outcome, show a notification.
    pub notify: bool,
    /// Freeze the screen while selecting.
    pub freeze: bool,
    /// Draw the pointer.
    pub cursor: bool,
    pub tone_mapping: ToneMapping,
    /// Where the roll-off starts, relative to reference white: 0.5 ..= 0.98.
    #[serde(deserialize_with = "knee")]
    pub tone_mapping_knee: f32,
    /// cd/m²: 0 takes the display's peak; otherwise 100 ..= 10 000 replaces it.
    #[serde(deserialize_with = "peak")]
    pub tone_mapping_peak: f32,
    /// A saved screenshot with HDR content in it, of a screen in HDR mode, is also saved as an
    /// HDR picture next to the PNG (`…-hdr.png`: 16 bits, PQ, BT.2020).
    pub hdr: bool,
    pub png_compression: PngCompression,
    /// The OCR program, looked up on `PATH` when it has no `/`.
    #[serde(deserialize_with = "command")]
    pub ocr_command: String,
    pub ocr_language: OcrLanguage,
    /// OCR also saves the image, without annotations (contract A19).
    pub ocr_save: bool,
    /// Copy (Ctrl+C) also saves the image, as Done does (contract A19).
    pub copy_saves: bool,
    /// The editor's palette, 1 ..= 16 colours.
    #[serde(deserialize_with = "palette")]
    pub colors: Vec<Rgba>,
    /// Stroke widths in logical pixels, 1 ..= 8 entries, each 0.5 ..= 64.
    #[serde(deserialize_with = "widths")]
    pub widths: Vec<f32>,
    /// The text size for each width, each 6 ..= 200; as many as `widths` (checked with the whole
    /// table, [`checked`]).
    #[serde(deserialize_with = "text_sizes")]
    pub text_sizes: Vec<f32>,
    /// Font family of text boxes; `""` is `[decorations] font`.
    pub text_font: String,
    pub text_bold: bool,
    /// Darkening outside the selection, 0 ..= 1.
    #[serde(deserialize_with = "dim")]
    pub dim: f32,
    pub window_snap: WindowSnap,
}

impl Default for ScreenshotConfig {
    fn default() -> Self {
        ScreenshotConfig {
            path: PathTemplate::default(),
            save: true,
            clipboard: true,
            notify: true,
            freeze: true,
            cursor: false,
            tone_mapping: ToneMapping::Rolloff,
            tone_mapping_knee: 0.90,
            tone_mapping_peak: 0.0,
            hdr: false,
            png_compression: PngCompression::Balanced,
            ocr_command: "tesseract".into(),
            ocr_language: OcrLanguage::default(),
            ocr_save: true,
            copy_saves: true,
            // The old QML tool's palette (R-PORT §6).
            colors: vec![
                Rgba::rgb(0xda, 0x44, 0x53),
                Rgba::rgb(0xf6, 0x74, 0x00),
                Rgba::rgb(0xfd, 0xbc, 0x4b),
                Rgba::rgb(0x27, 0xae, 0x60),
                Rgba::rgb(0x3d, 0xae, 0xe9),
                Rgba::rgb(0x9b, 0x59, 0xb6),
                Rgba::rgb(0xfc, 0xfc, 0xfc),
                Rgba::rgb(0x23, 0x26, 0x29),
            ],
            widths: vec![2.0, 4.0, 8.0],
            // The old tool's 12 + 3 × width.
            text_sizes: vec![18.0, 24.0, 36.0],
            text_font: String::new(),
            text_bold: true,
            dim: 0.45,
            window_snap: WindowSnap::Frame,
        }
    }
}

impl ScreenshotConfig {
    /// Checks what involves more than one key ([`checked`]).
    pub fn validate(&self) -> Result<(), String> {
        if self.text_sizes.len() != self.widths.len() {
            return Err(format!(
                "[screenshot] text_sizes has {} entries but widths has {}: give one text size per width",
                self.text_sizes.len(),
                self.widths.len()
            ));
        }
        Ok(())
    }

    /// How stills convert HDR-tagged surfaces, for an output whose display peak is `display_peak`
    /// cd/m² (`OutputColor::display_peak`): `tone_mapping_peak` replaces it when set.
    #[allow(dead_code)] // Used by the stills (SHOT.4).
    pub fn hdr_to_sdr(&self, display_peak: f32) -> HdrToSdr {
        match self.tone_mapping {
            ToneMapping::Clip => HdrToSdr::Clip,
            ToneMapping::Rolloff => HdrToSdr::Rolloff {
                knee: self.tone_mapping_knee,
                peak_cap: if self.tone_mapping_peak > 0.0 {
                    self.tone_mapping_peak
                } else {
                    display_peak
                },
            },
        }
    }

    /// One line for `skarn --check-config` (03 §14.3): the template and where a screenshot taken
    /// now would go, and the OCR program as found on `PATH` (a warning when missing, not an error).
    pub fn describe(&self) -> String {
        let next = match self.path.render(&Local::now(), &PathEnv::current()) {
            Ok(path) => path.display().to_string(),
            Err(err) => format!("error: {err}"),
        };
        let peak = if self.tone_mapping_peak > 0.0 {
            self.tone_mapping_peak.to_string()
        } else {
            "display".into()
        };
        let ocr = match find_program(&self.ocr_command) {
            Some(path) => path.display().to_string(),
            None => "not found".into(),
        };
        let list = |values: &[f32]| values.iter().map(f32::to_string).collect::<Vec<_>>().join(", ");
        let font = if self.text_font.is_empty() {
            String::new()
        } else {
            format!(" text_font={:?}", self.text_font)
        };
        format!(
            "path={} (next: {next}) save={} clipboard={} notify={} copy_saves={} freeze={} cursor={} \
             tone_mapping={} knee={:.2} peak={peak} hdr={} png={} ocr={} ({ocr}) -l {} ocr_save={} colors={} \
             widths=[{}] text_sizes=[{}]{font} text_bold={} dim={:.2} window_snap={}",
            self.path,
            self.save,
            self.clipboard,
            self.notify,
            self.copy_saves,
            self.freeze,
            self.cursor,
            self.tone_mapping.as_str(),
            self.tone_mapping_knee,
            self.hdr,
            self.png_compression.as_str(),
            self.ocr_command,
            self.ocr_language.as_str(),
            self.ocr_save,
            self.colors.len(),
            list(&self.widths),
            list(&self.text_sizes),
            self.text_bold,
            self.dim,
            self.window_snap.as_str()
        )
    }
}

/// Deserializes `[screenshot]` and checks what involves more than one key, for
/// [`crate::config::Config::screenshot`]'s `deserialize_with`: the error then carries the position
/// of the table, as a single key's carries the key's.
pub fn checked<'de, D: Deserializer<'de>>(deserializer: D) -> Result<ScreenshotConfig, D::Error> {
    let config = ScreenshotConfig::deserialize(deserializer)?;
    config.validate().map_err(de::Error::custom)?;
    Ok(config)
}

/// Where `command` would be run from: itself when it names a path, else the first executable
/// file of that name on `PATH`.
fn find_program(command: &str) -> Option<PathBuf> {
    let executable = |path: &Path| {
        path.metadata()
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    };
    if command.contains('/') {
        let path = PathBuf::from(command);
        return executable(&path).then_some(path);
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(command))
        .find(|candidate| executable(candidate))
}

fn knee<'de, D: Deserializer<'de>>(deserializer: D) -> Result<f32, D::Error> {
    let knee = f32::deserialize(deserializer)?;
    if (0.5..=0.98).contains(&knee) {
        Ok(knee)
    } else {
        Err(de::Error::custom(format!(
            "tone_mapping_knee {knee} is outside 0.5 ..= 0.98"
        )))
    }
}

fn peak<'de, D: Deserializer<'de>>(deserializer: D) -> Result<f32, D::Error> {
    let peak = f32::deserialize(deserializer)?;
    if peak == 0.0 || (100.0..=10_000.0).contains(&peak) {
        Ok(peak)
    } else {
        Err(de::Error::custom(format!(
            "tone_mapping_peak {peak} must be 0 (the display's peak) or 100 ..= 10000 cd/m²"
        )))
    }
}

fn command<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let command = String::deserialize(deserializer)?;
    if command.trim().is_empty() {
        Err(de::Error::custom("ocr_command is empty"))
    } else {
        Ok(command)
    }
}

fn palette<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<Rgba>, D::Error> {
    let colors = Vec::<Rgba>::deserialize(deserializer)?;
    if (1..=16).contains(&colors.len()) {
        Ok(colors)
    } else {
        Err(de::Error::custom(format!(
            "colors has {} entries; give 1 to 16",
            colors.len()
        )))
    }
}

/// A list of 1 ..= 8 numbers, each within `range`.
fn sizes<'de, D: Deserializer<'de>>(
    deserializer: D,
    key: &str,
    range: std::ops::RangeInclusive<f32>,
) -> Result<Vec<f32>, D::Error> {
    let values = Vec::<f32>::deserialize(deserializer)?;
    if !(1..=8).contains(&values.len()) {
        return Err(de::Error::custom(format!(
            "{key} has {} entries; give 1 to 8",
            values.len()
        )));
    }
    if let Some(bad) = values.iter().find(|value| !range.contains(value)) {
        return Err(de::Error::custom(format!(
            "{key}: {bad} is outside {} ..= {}",
            range.start(),
            range.end()
        )));
    }
    Ok(values)
}

fn widths<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<f32>, D::Error> {
    sizes(deserializer, "widths", 0.5..=64.0)
}

fn text_sizes<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<f32>, D::Error> {
    sizes(deserializer, "text_sizes", 6.0..=200.0)
}

fn dim<'de, D: Deserializer<'de>>(deserializer: D) -> Result<f32, D::Error> {
    let dim = f32::deserialize(deserializer)?;
    if (0.0..=1.0).contains(&dim) {
        Ok(dim)
    } else {
        Err(de::Error::custom(format!("dim {dim} is outside 0 ..= 1")))
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;
    use crate::config::parse;

    fn at(y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> DateTime<Local> {
        Local.with_ymd_and_hms(y, mo, d, h, mi, s).earliest().unwrap()
    }

    fn env() -> PathEnv {
        PathEnv {
            home: PathBuf::from("/home/me"),
            pictures: PathBuf::from("/data/Bilder"),
            ..PathEnv::sample()
        }
    }

    fn template(text: &str) -> Result<PathTemplate, String> {
        PathTemplate::try_from(text.to_owned())
    }

    #[test]
    fn defaults() {
        let config = parse("").unwrap().screenshot;
        assert_eq!(config, ScreenshotConfig::default());
        assert_eq!(config.path.as_str(), DEFAULT_PATH);
        // Contract A19: Done saves and copies, Copy and OCR save too, and bind screenshots notify.
        assert!(config.save && config.clipboard && config.notify && config.copy_saves && config.ocr_save);
        assert!(config.freeze && !config.cursor && config.text_bold);
        // The HDR picture is asked for, never made unasked.
        assert!(!config.hdr);
        assert_eq!(config.tone_mapping, ToneMapping::Rolloff);
        assert_eq!(config.tone_mapping_knee, 0.90);
        assert_eq!(config.tone_mapping_peak, 0.0);
        assert_eq!(config.colors.len(), 8);
        assert_eq!(config.colors[0], Rgba::parse("#da4453").unwrap());
        assert_eq!(config.colors[7], Rgba::parse("#232629").unwrap());
        assert_eq!(config.text_sizes.len(), config.widths.len());
        assert_eq!(config.ocr_language.as_str(), "eng");
        // An empty table is the defaults too.
        assert_eq!(parse("[screenshot]\n").unwrap().screenshot, ScreenshotConfig::default());
        // The default template is one the parser accepts.
        assert_eq!(template(DEFAULT_PATH).unwrap(), PathTemplate::default());
    }

    #[test]
    fn every_key_parses() {
        let config = parse(
            r##"
[screenshot]
path = "~/Shots/%Y/%m/shot-%H%M%S.PNG"
save = false
clipboard = false
notify = false
freeze = false
cursor = true
tone_mapping = "clip"
tone_mapping_knee = 0.75
tone_mapping_peak = 1000
hdr = true
png_compression = "high"
ocr_command = "/usr/local/bin/tesseract"
ocr_language = "eng+swe"
ocr_save = false
copy_saves = false
colors = ["#ff0000", "#00ff0080"]
widths = [1.5, 3]
text_sizes = [12, 20]
text_font = "Inter"
text_bold = false
dim = 0.0
window_snap = "client"
"##,
        )
        .unwrap()
        .screenshot;
        assert_eq!(config.path.as_str(), "~/Shots/%Y/%m/shot-%H%M%S.PNG");
        assert!(!config.save && !config.clipboard && !config.notify && !config.freeze && config.cursor);
        assert_eq!(config.tone_mapping, ToneMapping::Clip);
        assert_eq!(config.tone_mapping_knee, 0.75);
        assert_eq!(config.tone_mapping_peak, 1000.0);
        assert!(config.hdr);
        assert_eq!(config.png_compression, PngCompression::High);
        assert_eq!(config.ocr_command, "/usr/local/bin/tesseract");
        assert_eq!(config.ocr_language.as_str(), "eng+swe");
        assert!(!config.ocr_save && !config.copy_saves && !config.text_bold);
        assert_eq!(config.colors, vec![Rgba::rgb(255, 0, 0), Rgba::rgba(0, 255, 0, 0x80)]);
        assert_eq!(config.widths, vec![1.5, 3.0]);
        assert_eq!(config.text_sizes, vec![12.0, 20.0]);
        assert_eq!(config.text_font, "Inter");
        assert_eq!(config.dim, 0.0);
        assert_eq!(config.window_snap, WindowSnap::Client);
    }

    /// Every key with a bad value fails the file, naming the line and column of the value.
    #[test]
    fn bad_values_have_positions() {
        let cases = [
            ("path", "\"relative/%Y.png\""),
            ("path", "\"/tmp/%Q.png\""),
            ("path", "\"/tmp/shot.jpg\""),
            ("path", "\"\""),
            ("path", "\"$FOO/shot.png\""),
            ("path", "\"${HOME/shot.png\""),
            ("save", "1"),
            ("clipboard", "\"yes\""),
            ("notify", "0"),
            ("freeze", "\"no\""),
            ("cursor", "2"),
            ("tone_mapping", "\"perceptual\""),
            ("tone_mapping_knee", "0.99"),
            ("tone_mapping_knee", "0.4"),
            ("tone_mapping_knee", "nan"),
            ("tone_mapping_peak", "50"),
            ("tone_mapping_peak", "20000"),
            ("tone_mapping_peak", "-1"),
            ("hdr", "\"on\""),
            ("png_compression", "\"best\""),
            ("ocr_command", "\"\""),
            ("ocr_command", "\"  \""),
            ("ocr_language", "\"eng swe\""),
            ("ocr_language", "\"eng+\""),
            ("ocr_language", "\"-l\""),
            ("ocr_save", "\"true\""),
            ("copy_saves", "3"),
            ("colors", "[]"),
            ("colors", "[\"#zzzzzz\"]"),
            ("colors", "[\"#000\", \"#000\", \"#000\", \"#000\", \"#000\", \"#000\", \"#000\", \"#000\", \"#000\", \"#000\", \"#000\", \"#000\", \"#000\", \"#000\", \"#000\", \"#000\", \"#000\"]"),
            ("widths", "[]"),
            ("widths", "[0.25]"),
            ("widths", "[65]"),
            ("widths", "[1, 1, 1, 1, 1, 1, 1, 1, 1]"),
            ("text_sizes", "[5]"),
            ("text_sizes", "[201]"),
            ("text_font", "3"),
            ("text_bold", "\"bold\""),
            ("dim", "1.5"),
            ("dim", "-0.1"),
            ("window_snap", "\"window\""),
        ];
        for (key, value) in cases {
            let text = format!("[screenshot]\n{key} = {value}\n");
            let err = parse(&text).expect_err(&format!("{key} = {value} should fail"));
            assert!(err.starts_with("line 2, column "), "{key} = {value}: {err}");
        }
        let err = parse("[screenshot]\nbogus = 1\n").unwrap_err();
        assert!(err.starts_with("line 2, column 1:"), "{err}");
    }

    #[test]
    fn text_sizes_match_widths() {
        let err = parse("[screenshot]\nwidths = [2, 4]\n").unwrap_err();
        assert!(err.contains("text_sizes") && err.contains("line "), "{err}");
        parse("[screenshot]\nwidths = [2, 4]\ntext_sizes = [10, 20]\n").unwrap();
    }

    /// 03 §10 rule 5: the user's setting.
    #[test]
    fn the_users_path() {
        let path = template("/mnt/HDD/Pictures/Screenshots/Screenshot_%Y%m%d_%H%M%S.png").unwrap();
        assert_eq!(
            path.render(&at(2026, 9, 25, 14, 15, 3), &env()).unwrap(),
            PathBuf::from("/mnt/HDD/Pictures/Screenshots/Screenshot_20260925_141503.png")
        );
        let config = parse("[screenshot]\npath = \"/mnt/HDD/Pictures/Screenshots/Screenshot_%Y%m%d_%H%M%S.png\"\n")
            .unwrap()
            .screenshot;
        assert_eq!(config.path, path);
    }

    #[test]
    fn variables_expand() {
        let time = at(2026, 1, 2, 3, 4, 5);
        let render = |text: &str| template(text).unwrap().render(&time, &env()).unwrap();
        assert_eq!(
            render(DEFAULT_PATH),
            PathBuf::from("/data/Bilder/Screenshots/Screenshot_20260102_030405.png")
        );
        assert_eq!(render("~/s/%H.png"), PathBuf::from("/home/me/s/03.png"));
        assert_eq!(render("$HOME/a.png"), PathBuf::from("/home/me/a.png"));
        assert_eq!(render("${HOME}/a.png"), PathBuf::from("/home/me/a.png"));
        assert_eq!(render("${XDG_PICTURES_DIR}x.png"), PathBuf::from("/data/Bilderx.png"));
        // `%D` makes subdirectories; a `%%` is a literal percent sign.
        assert_eq!(render("/s/%D/100%%.png"), PathBuf::from("/s/01/02/26/100%.png"));
        // A `~` that does not start the template is kept.
        assert_eq!(render("/s/~/a.png"), PathBuf::from("/s/~/a.png"));
        // Directories are spliced in after formatting, so their `%` stays.
        let odd = PathEnv {
            home: PathBuf::from("/home/100%Y"),
            pictures: PathBuf::from("/p"),
            ..PathEnv::sample()
        };
        assert_eq!(
            template("$HOME/%Y.png").unwrap().render(&time, &odd).unwrap(),
            PathBuf::from("/home/100%Y/2026.png")
        );
        // The extension is checked in any case.
        assert!(template("/a/b.PnG").is_ok());
    }

    #[test]
    fn describe_names_every_key() {
        let config = parse("[screenshot]\nocr_command = \"/nonexistent/tesseract\"\ntone_mapping_peak = 1015\n")
            .unwrap()
            .screenshot;
        let line = config.describe();
        for part in [
            "path=$XDG_PICTURES_DIR/Screenshots/Screenshot_%Y%m%d_%H%M%S.png (next: /",
            " save=true clipboard=true notify=true copy_saves=true freeze=true cursor=false",
            " tone_mapping=rolloff knee=0.90 peak=1015 hdr=false png=balanced",
            " ocr=/nonexistent/tesseract (not found) -l eng ocr_save=true colors=8",
            " widths=[2, 4, 8] text_sizes=[18, 24, 36] text_bold=true dim=0.45 window_snap=frame",
        ] {
            assert!(line.contains(part), "{part:?} not in {line:?}");
        }
        assert!(ScreenshotConfig::default().describe().contains(" peak=display "));
    }

    #[test]
    fn hdr_to_sdr_takes_the_cap() {
        let mut config = ScreenshotConfig::default();
        assert_eq!(
            config.hdr_to_sdr(1015.0),
            HdrToSdr::Rolloff {
                knee: 0.9,
                peak_cap: 1015.0
            }
        );
        config.tone_mapping_peak = 400.0;
        assert_eq!(
            config.hdr_to_sdr(1015.0),
            HdrToSdr::Rolloff {
                knee: 0.9,
                peak_cap: 400.0
            }
        );
        config.tone_mapping = ToneMapping::Clip;
        assert_eq!(config.hdr_to_sdr(1015.0), HdrToSdr::Clip);
    }

    /// The bind action is IPC.1's `Action::Screenshot`, with the IPC's target spellings (A17).
    #[test]
    fn bind_actions() {
        use skarn_ipc::action::{Action, ShotTarget};
        let binds = |text: &str| parse(&format!("[binds]\n{text}\n")).map(|config| config.binds);
        let action = |text: &str| {
            let binds = binds(text).unwrap();
            let value = binds.values().next().unwrap().clone();
            match value {
                skarn_ipc::bind::BindValue::Bind { action, .. } => action,
                other => panic!("{other:?}"),
            }
        };
        let Action::Screenshot(spec) = action("\"Print\" = \"screenshot\"") else {
            panic!()
        };
        assert_eq!(spec.target, ShotTarget::Interactive);
        assert!(!spec.edit);
        let Action::Screenshot(spec) = action("\"Alt+Print\" = { screenshot = \"focused-window\" }") else {
            panic!()
        };
        assert_eq!(spec.target, ShotTarget::FocusedWindow);
        let Action::Screenshot(spec) =
            action("\"Super+Print\" = { screenshot = { target = \"focused-output\", edit = true } }")
        else {
            panic!()
        };
        assert_eq!(spec.target, ShotTarget::FocusedOutput);
        assert!(spec.edit);
        let Action::Screenshot(spec) =
            action("\"Shift+Print\" = { screenshot = { target = \"focused-output\", clipboard = false } }")
        else {
            panic!()
        };
        assert_eq!(spec.clipboard, Some(false));
        assert_eq!(spec.save, None);
        // 03's own spellings are not accepted, nor unknown keys, and each error has a position.
        for bad in [
            "\"Print\" = { screenshot = \"window\" }",
            "\"Print\" = { screenshot = \"region\" }",
            "\"Print\" = { screenshot = { bogus = 1 } }",
            "\"Print\" = { screenshot = { target = \"interactive\", edit = true } }",
        ] {
            let err = binds(bad).expect_err(bad);
            assert!(err.starts_with("line 2, column "), "{bad}: {err}");
        }
    }
}
