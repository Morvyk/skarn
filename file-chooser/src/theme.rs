//! The dialog's look, from Skarn's `[decorations]` (04 §8.3, contract D48): the colours, font
//! and icon theme of Skarn's titlebars, so the dialog matches the windows around it without a
//! protocol of its own, and looks the same when it runs outside Skarn.
//!
//! The chooser reads Skarn's `config.toml` itself, and leniently. Skarn refuses a file with an
//! unknown key or a wrong value; the dialog must never refuse to start over Skarn's config, so
//! it takes `[decorations]` key by key, ignores everything else, and falls back to Skarn's
//! default for each key that is missing or unusable. The file is read once: the dialog lives
//! for seconds.
//!
//! The colour syntax and the defaults are copies of Skarn's (`Rgba::parse` in
//! `src/decor/image.rs`, `DecorationsConfig::default()` in `src/decor/mod.rs`): Skarn is a
//! binary crate, which nothing can depend on. `config.example.toml` writes out Skarn's
//! defaults, and a test holds the copies to it.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use iced::theme::Palette;
use iced::{Color, Font};
use tracing::debug;

/// The name of Skarn's config file in its config directory.
const CONFIG_FILE_NAME: &str = "config.toml";

/// `Palette.success`, which Skarn has no colour for: the green of a finished action.
const SUCCESS: Rgba = Rgba::rgb(0x3f, 0xa3, 0x5a);

/// `Palette.warning`, which Skarn has no colour for.
const WARNING: Rgba = Rgba::rgb(0xd6, 0xa1, 0x3a);

/// The text size range, before the one pixel [`text_size`] adds. Skarn's titlebar font may be
/// anything from 4 to 96 pixels; a list and its buttons need a size they can lay out.
const TEXT_SIZE_RANGE: (f32, f32) = (10.0, 24.0);

/// Skarn's config file: `config.toml` in `$XDG_CONFIG_HOME/skarn` (when absolute, as Skarn and
/// the base directory specification have it), else in `~/.config/skarn`.
pub fn config_file() -> Option<PathBuf> {
    dirs::config_dir().map(|dir| dir.join("skarn").join(CONFIG_FILE_NAME))
}

/// A straight (not premultiplied) 8-bit sRGB colour with alpha, as Skarn's config writes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Rgba {
    /// An opaque colour.
    pub const fn rgb(r: u8, g: u8, b: u8) -> Rgba {
        Rgba { r, g, b, a: 255 }
    }

    /// A colour with alpha.
    #[allow(clippy::self_named_constructors)]
    pub const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Rgba {
        Rgba { r, g, b, a }
    }

    /// Parses `#rgb`, `#rgba`, `#rrggbb` or `#rrggbbaa` (the `#` is optional), exactly as
    /// Skarn's `Rgba::parse` (`src/decor/image.rs`) does, so a colour Skarn takes is one the
    /// dialog takes.
    pub fn parse(text: &str) -> Result<Rgba, String> {
        let hex = text.trim().trim_start_matches('#');
        let invalid = || format!("{text:?} is not a hex colour (#rrggbb or #rrggbbaa)");
        let nibble = |c: u8| {
            (c as char)
                .to_digit(16)
                .map(|d| d as u8)
                .ok_or_else(invalid)
        };
        let bytes = hex.as_bytes();
        let channels: Vec<u8> = match bytes.len() {
            3 | 4 => bytes
                .iter()
                .map(|&c| nibble(c).map(|d| d * 17))
                .collect::<Result<_, _>>()?,
            6 | 8 => bytes
                .chunks(2)
                .map(|pair| Ok::<u8, String>(nibble(pair[0])? * 16 + nibble(pair[1])?))
                .collect::<Result<_, _>>()?,
            _ => return Err(invalid()),
        };
        Ok(Rgba {
            r: channels[0],
            g: channels[1],
            b: channels[2],
            a: channels.get(3).copied().unwrap_or(255),
        })
    }

    /// `self` without its alpha.
    fn opaque(self) -> Rgba {
        Rgba { a: 255, ..self }
    }

    /// `self` blended over the opaque colour `below`: the opaque colour it shows as there.
    fn over(self, below: Rgba) -> Rgba {
        let a = u32::from(self.a);
        let mix = |top: u8, bottom: u8| {
            ((u32::from(top) * a + u32::from(bottom) * (255 - a) + 127) / 255) as u8
        };
        Rgba::rgb(
            mix(self.r, below.r),
            mix(self.g, below.g),
            mix(self.b, below.b),
        )
    }

    fn to_color(self) -> Color {
        Color::from_rgba8(self.r, self.g, self.b, f32::from(self.a) / 255.0)
    }
}

/// The keys of Skarn's `[decorations]` the dialog uses, with Skarn's defaults. The titlebar's
/// geometry and `bold` are Skarn's business alone.
#[derive(Clone, Debug, PartialEq)]
pub struct Decorations {
    /// Font family (`""`: the sans-serif default).
    pub font: String,
    /// Font size in logical pixels.
    pub font_size: f32,
    /// Icon theme name (`""`: detect it as Skarn does).
    pub icon_theme: String,
    pub active_background: Rgba,
    pub active_text: Rgba,
    pub inactive_background: Rgba,
    pub inactive_text: Rgba,
    pub button_hover: Rgba,
    pub close_hover: Rgba,
    pub active_border: Rgba,
    pub inactive_border: Rgba,
}

/// Skarn's `DecorationsConfig::default()` (`src/decor/mod.rs`), as far as the dialog uses it.
impl Default for Decorations {
    fn default() -> Decorations {
        Decorations {
            font: String::new(),
            font_size: 13.0,
            icon_theme: String::new(),
            active_background: Rgba::rgb(0x29, 0x2c, 0x30),
            active_text: Rgba::rgb(0xfc, 0xfc, 0xfc),
            inactive_background: Rgba::rgb(0x20, 0x23, 0x26),
            inactive_text: Rgba::rgb(0xa1, 0xa9, 0xb1),
            button_hover: Rgba::rgba(0xff, 0xff, 0xff, 0x28),
            close_hover: Rgba::rgb(0xda, 0x44, 0x53),
            active_border: Rgba::rgb(0x3d, 0xae, 0xe9),
            inactive_border: Rgba::rgb(0x20, 0x23, 0x26),
        }
    }
}

impl Decorations {
    /// `[decorations]` of the config file at `path`; the defaults when there is no such file
    /// or it cannot be read. What was ignored is logged at debug level: Skarn itself complains
    /// about its config, the dialog has no business doing it again.
    pub fn load(path: &Path) -> Decorations {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                debug!(path = %path.display(), "no config file: default theme");
                return Decorations::default();
            }
            Err(err) => {
                debug!(path = %path.display(), "cannot read the config: {err}; default theme");
                return Decorations::default();
            }
        };
        let (decorations, ignored) = Decorations::read(&text);
        for reason in ignored {
            debug!(path = %path.display(), "config ignored: {reason}");
        }
        decorations
    }

    /// `[decorations]` of the config text `text`, read leniently: a key that is missing or
    /// `""` keeps its default (as it does for Skarn), and so does one whose value is unusable,
    /// which the list returned describes. Unknown keys and the other tables are ignored, whatever they hold, but
    /// without valid TOML there is nothing to read at all.
    pub fn read(text: &str) -> (Decorations, Vec<String>) {
        let mut decorations = Decorations::default();
        let mut ignored = Vec::new();
        let table = match toml::from_str::<toml::Table>(text) {
            Ok(table) => table,
            Err(err) => {
                ignored.push(format!("the file is not valid TOML: {err}"));
                return (decorations, ignored);
            }
        };
        let Some(section) = table.get("decorations") else {
            return (decorations, ignored);
        };
        let Some(section) = section.as_table() else {
            ignored.push("decorations is not a table".into());
            return (decorations, ignored);
        };

        let mut keys = Keys {
            section,
            ignored: &mut ignored,
        };
        let d = &mut decorations;
        keys.take("font", string, &mut d.font);
        keys.take("font_size", number, &mut d.font_size);
        keys.take("icon_theme", string, &mut d.icon_theme);
        keys.take("active_background", colour, &mut d.active_background);
        keys.take("active_text", colour, &mut d.active_text);
        keys.take("inactive_background", colour, &mut d.inactive_background);
        keys.take("inactive_text", colour, &mut d.inactive_text);
        keys.take("button_hover", colour, &mut d.button_hover);
        keys.take("close_hover", colour, &mut d.close_hover);
        keys.take("active_border", colour, &mut d.active_border);
        keys.take("inactive_border", colour, &mut d.inactive_border);
        (decorations, ignored)
    }
}

/// The keys of `[decorations]`, taken one by one.
struct Keys<'a> {
    section: &'a toml::Table,
    /// Why values were ignored.
    ignored: &'a mut Vec<String>,
}

impl Keys<'_> {
    /// Sets `value` to what `parse` makes of `key`'s value, if the section has the key, its
    /// value is not `""` and `parse` accepts it; otherwise records why not (unless the key is
    /// missing or empty) and leaves `value` alone.
    fn take<T>(&mut self, key: &str, parse: fn(&toml::Value) -> Result<T, String>, value: &mut T) {
        let given = self.section.get(key).filter(|given| given.as_str() != Some(""));
        match given.map(parse) {
            None => {}
            Some(Ok(parsed)) => *value = parsed,
            Some(Err(reason)) => self.ignored.push(format!("decorations.{key}: {reason}")),
        }
    }
}

fn colour(value: &toml::Value) -> Result<Rgba, String> {
    Rgba::parse(
        value
            .as_str()
            .ok_or_else(|| wrong_type(value, "a colour string"))?,
    )
}

fn string(value: &toml::Value) -> Result<String, String> {
    value
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| wrong_type(value, "a string"))
}

/// A finite number, integer or not (`font_size = 13` is an integer to TOML, a float to Skarn).
fn number(value: &toml::Value) -> Result<f32, String> {
    let number = match value {
        toml::Value::Integer(number) => *number as f32,
        toml::Value::Float(number) => *number as f32,
        _ => return Err(wrong_type(value, "a number")),
    };
    if number.is_finite() {
        Ok(number)
    } else {
        Err(format!("{number} is not a finite number"))
    }
}

fn wrong_type(value: &toml::Value, expected: &str) -> String {
    format!("{} is not {expected}", value.type_str())
}

/// The dialog's colours, font and icon theme, made from `[decorations]` (04 §8.3).
///
/// The dialog's window is opaque, so every colour but [`Theme::hover`] is opaque too: the
/// background loses its alpha (Skarn's translucent titlebar shows the windows below it, which
/// the dialog cannot), and the other colours are blended over the background, the surface
/// they are mostly drawn on.
#[derive(Clone, Debug, PartialEq)]
pub struct Theme {
    /// The window, the list and the footer (`inactive_background`).
    pub background: Color,
    /// The sidebar, the header, the column header, the prompts' cards and the text inputs
    /// (`active_background`).
    pub surface: Color,
    /// Text (`active_text`).
    pub text: Color,
    /// Secondary text: sizes, dates, section labels, placeholders, and the entries a folder
    /// dialog shows but does not offer (`inactive_text`).
    pub dim_text: Color,
    /// The selection, the focus ring and the default button (`active_border`).
    pub accent: Color,
    /// Separators and the borders of inputs (`inactive_border`).
    pub separator: Color,
    /// Laid over a hovered row or crumb, with its alpha (`button_hover`).
    pub hover: Color,
    /// The error banner and the Replace button (`close_hover`).
    pub danger: Color,
    /// The text font: the configured family, else sans-serif, which cosmic-text resolves as
    /// it does for Skarn's titles.
    pub font: Font,
    /// The default text size in logical pixels.
    pub text_size: f32,
    /// The icon theme to try first; `None` to detect it as Skarn does.
    pub icon_theme: Option<String>,
}

impl Theme {
    /// The theme of Skarn's config file ([`config_file`]), or the defaults.
    pub fn load() -> Theme {
        let decorations = match config_file() {
            Some(path) => Decorations::load(&path),
            None => {
                debug!("no config directory (neither XDG_CONFIG_HOME nor HOME): default theme");
                Decorations::default()
            }
        };
        Theme::new(&decorations)
    }

    /// The theme of `decorations`.
    ///
    /// A configured font family's name is leaked: iced's font names are `&'static str`, and the
    /// dialog makes one theme.
    pub fn new(decorations: &Decorations) -> Theme {
        let background = decorations.inactive_background.opaque();
        let on_background = |colour: Rgba| colour.over(background).to_color();
        let font = match decorations.font.trim() {
            "" => Font::DEFAULT,
            family => Font::with_name(Box::leak(family.to_owned().into_boxed_str())),
        };
        let icon_theme = decorations.icon_theme.trim();
        Theme {
            background: background.to_color(),
            surface: on_background(decorations.active_background),
            text: on_background(decorations.active_text),
            dim_text: on_background(decorations.inactive_text),
            accent: on_background(decorations.active_border),
            separator: on_background(decorations.inactive_border),
            hover: decorations.button_hover.to_color(),
            danger: on_background(decorations.close_hover),
            font,
            text_size: text_size(decorations.font_size),
            icon_theme: (!icon_theme.is_empty()).then(|| icon_theme.to_owned()),
        }
    }

    /// The iced theme: [`Theme::background`], [`Theme::text`], [`Theme::accent`] as primary and
    /// [`Theme::danger`], with iced's own extended palette, which is dark or light as the
    /// background is: a light Skarn gives a light dialog.
    pub fn iced(&self) -> iced::Theme {
        iced::Theme::custom(
            "Skarn",
            Palette {
                background: self.background,
                text: self.text,
                primary: self.accent,
                success: SUCCESS.to_color(),
                warning: WARNING.to_color(),
                danger: self.danger,
            },
        )
    }
}

/// The dialog's text size for Skarn's titlebar `font_size`: one pixel larger, as lists and
/// labels read smaller than a title, within [`TEXT_SIZE_RANGE`]. The default 13 gives 14.
fn text_size(font_size: f32) -> f32 {
    let (min, max) = TEXT_SIZE_RANGE;
    font_size.clamp(min, max) + 1.0
}

#[cfg(test)]
mod tests {
    use super::*;

    use iced::font::Family;

    /// The repository's example config, which writes out Skarn's defaults.
    const EXAMPLE_CONFIG: &str = include_str!("../../config.example.toml");

    fn read(text: &str) -> Decorations {
        let (decorations, _) = Decorations::read(text);
        decorations
    }

    #[test]
    fn the_defaults_are_those_of_the_example_config() {
        let (decorations, ignored) = Decorations::read(EXAMPLE_CONFIG);
        assert_eq!(ignored, Vec::<String>::new());
        assert_eq!(decorations, Decorations::default());
        // Every key the dialog reads is written out there, so a default that matched only
        // because the key went missing is caught too.
        let table: toml::Table = toml::from_str(EXAMPLE_CONFIG).unwrap();
        let section = table["decorations"].as_table().unwrap();
        for key in [
            "font",
            "font_size",
            "icon_theme",
            "active_background",
            "active_text",
            "inactive_background",
            "inactive_text",
            "button_hover",
            "close_hover",
            "active_border",
            "inactive_border",
        ] {
            assert!(
                section.contains_key(key),
                "config.example.toml lacks decorations.{key}"
            );
        }
    }

    #[test]
    fn a_missing_file_gives_the_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let decorations = Decorations::load(&dir.path().join("config.toml"));
        assert_eq!(decorations, Decorations::default());
        // A directory where the file should be cannot be read either.
        assert_eq!(Decorations::load(dir.path()), Decorations::default());
    }

    #[test]
    fn keys_are_read_from_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            "[decorations]\nfont = \"Inter\"\nfont_size = 15.5\nicon_theme = \"Papirus\"\n\
             active_border = \"#3584e4\"\n",
        )
        .unwrap();
        let decorations = Decorations::load(&path);
        assert_eq!(
            decorations,
            Decorations {
                font: "Inter".into(),
                font_size: 15.5,
                icon_theme: "Papirus".into(),
                active_border: Rgba::rgb(0x35, 0x84, 0xe4),
                ..Decorations::default()
            }
        );
    }

    #[test]
    fn an_invalid_value_falls_back_for_its_key_alone() {
        let (decorations, ignored) = Decorations::read(
            "[decorations]\n\
             active_background = \"#12345\"\n\
             active_text = 7\n\
             inactive_text = \"#zzz\"\n\
             font = [\"Inter\"]\n\
             font_size = \"big\"\n\
             close_hover = \"#c01c28\"\n",
        );
        assert_eq!(
            decorations,
            Decorations {
                close_hover: Rgba::rgb(0xc0, 0x1c, 0x28),
                ..Decorations::default()
            }
        );
        assert_eq!(ignored.len(), 5, "{ignored:?}");
        assert!(
            ignored[0].starts_with("decorations.font: array is not a string"),
            "{ignored:?}"
        );
        assert!(ignored
            .iter()
            .any(|reason| reason.starts_with("decorations.active_background")));

        // TOML's inf and nan are numbers, but no font size.
        assert_eq!(read("[decorations]\nfont_size = inf").font_size, 13.0);
        assert_eq!(read("[decorations]\nfont_size = nan").font_size, 13.0);
        assert_eq!(read("[decorations]\nfont_size = 16").font_size, 16.0);
    }

    #[test]
    fn an_empty_value_keeps_the_default_quietly() {
        let (decorations, ignored) = Decorations::read(
            "[decorations]\n\
             active_background = \"\"\n\
             font = \"\"\n\
             close_hover = \"#c01c28\"\n",
        );
        assert!(ignored.is_empty(), "{ignored:?}");
        assert_eq!(
            decorations,
            Decorations {
                close_hover: Rgba::rgb(0xc0, 0x1c, 0x28),
                ..Decorations::default()
            }
        );
    }

    #[test]
    fn unknown_keys_and_other_tables_are_ignored() {
        let (decorations, ignored) = Decorations::read(
            "unknown_top = 1\n\
             [general]\nportal = \"not a boolean\"\n\
             [binds]\n\"Super+Nonsense\" = { what = 3 }\n\
             [decorations]\ntitlebar_height = \"tall\"\nfuture_key = true\n\
             inactive_background = \"#fafafa\"\n\
             [decorations.nested]\nx = 1\n",
        );
        assert!(ignored.is_empty(), "{ignored:?}");
        assert_eq!(decorations.inactive_background, Rgba::rgb(0xfa, 0xfa, 0xfa));
    }

    #[test]
    fn a_broken_file_gives_the_defaults() {
        for text in [
            "[decorations\nfont = \"Inter\"",
            "[decorations]\nfont = ",
            "decorations = 3",
        ] {
            let (decorations, ignored) = Decorations::read(text);
            assert_eq!(decorations, Decorations::default(), "{text:?}");
            assert_eq!(ignored.len(), 1, "{text:?}: {ignored:?}");
        }
        assert_eq!(read(""), Decorations::default());
    }

    #[test]
    fn colours_parse_as_skarn_parses_them() {
        assert_eq!(Rgba::parse("#1e1e22"), Ok(Rgba::rgb(0x1e, 0x1e, 0x22)));
        assert_eq!(Rgba::parse("1e1e22"), Ok(Rgba::rgb(0x1e, 0x1e, 0x22)));
        assert_eq!(
            Rgba::parse(" #ffffff28 "),
            Ok(Rgba::rgba(0xff, 0xff, 0xff, 0x28))
        );
        assert_eq!(Rgba::parse("#fa0"), Ok(Rgba::rgb(0xff, 0xaa, 0x00)));
        assert_eq!(Rgba::parse("#fa08"), Ok(Rgba::rgba(0xff, 0xaa, 0x00, 0x88)));
        assert_eq!(Rgba::parse("#ABCDEF"), Ok(Rgba::rgb(0xab, 0xcd, 0xef)));
        for bad in [
            "",
            "#",
            "#12",
            "#12345",
            "#1234567",
            "#123456789",
            "#gg0000",
            "#ééé",
        ] {
            assert!(Rgba::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_default_theme() {
        let theme = Theme::new(&Decorations::default());
        assert_eq!(theme.background, Color::from_rgb8(0x20, 0x23, 0x26));
        assert_eq!(theme.surface, Color::from_rgb8(0x29, 0x2c, 0x30));
        assert_eq!(theme.text, Color::from_rgb8(0xfc, 0xfc, 0xfc));
        assert_eq!(theme.dim_text, Color::from_rgb8(0xa1, 0xa9, 0xb1));
        assert_eq!(theme.accent, Color::from_rgb8(0x3d, 0xae, 0xe9));
        assert_eq!(theme.separator, Color::from_rgb8(0x20, 0x23, 0x26));
        assert_eq!(theme.danger, Color::from_rgb8(0xda, 0x44, 0x53));
        assert_eq!(theme.font, Font::DEFAULT);
        assert_eq!(theme.text_size, 14.0);
        assert_eq!(theme.icon_theme, None);

        let iced = theme.iced();
        assert!(iced.extended_palette().is_dark);
        assert_eq!(iced.palette().primary, theme.accent);
        assert_eq!(iced.palette().danger, theme.danger);
    }

    #[test]
    fn alpha_is_blended_away_except_for_the_hover() {
        let theme = Theme::new(&Decorations {
            inactive_background: Rgba::rgba(0x10, 0x20, 0x30, 0x80),
            active_text: Rgba::rgba(0xff, 0xff, 0xff, 0x80),
            active_border: Rgba::rgba(0x00, 0x00, 0x00, 0x00),
            button_hover: Rgba::rgba(0x00, 0x00, 0x00, 0x40),
            ..Decorations::default()
        });
        // The window cannot show through, so its background is the colour as it is.
        assert_eq!(theme.background, Color::from_rgb8(0x10, 0x20, 0x30));
        // Half white over it: (255 * 128 + 16 * 127 + 127) / 255 = 136, and so on.
        assert_eq!(theme.text, Color::from_rgb8(0x88, 0x90, 0x98));
        // Fully transparent is the background itself.
        assert_eq!(theme.accent, theme.background);
        // The hover is laid over rows, which blends it where it is drawn.
        assert_eq!(theme.hover, Color::from_rgba8(0, 0, 0, 64.0 / 255.0));
        for colour in [
            theme.background,
            theme.surface,
            theme.text,
            theme.dim_text,
            theme.danger,
        ] {
            assert_eq!(colour.a, 1.0);
        }
    }

    #[test]
    fn a_light_skarn_gives_a_light_dialog() {
        let theme = Theme::new(&Decorations {
            active_background: Rgba::rgb(0xeb, 0xeb, 0xed),
            inactive_background: Rgba::rgb(0xfa, 0xfa, 0xfb),
            active_text: Rgba::rgb(0x1e, 0x1e, 0x22),
            ..Decorations::default()
        });
        assert!(!theme.iced().extended_palette().is_dark);
    }

    #[test]
    fn font_size_and_icon_theme() {
        let theme = |decorations: Decorations| Theme::new(&decorations);
        let sized = |font_size| {
            theme(Decorations {
                font_size,
                ..Decorations::default()
            })
        };
        assert_eq!(sized(13.0).text_size, 14.0);
        assert_eq!(sized(15.5).text_size, 16.5);
        assert_eq!(sized(4.0).text_size, 11.0);
        assert_eq!(sized(-3.0).text_size, 11.0);
        assert_eq!(sized(96.0).text_size, 25.0);

        let named = theme(Decorations {
            font: " Inter ".into(),
            icon_theme: " Papirus-Dark ".into(),
            ..Decorations::default()
        });
        assert_eq!(named.font.family, Family::Name("Inter"));
        assert_eq!(named.icon_theme.as_deref(), Some("Papirus-Dark"));
        let blank = theme(Decorations {
            font: "  ".into(),
            icon_theme: " ".into(),
            ..Decorations::default()
        });
        assert_eq!(blank.font, Font::DEFAULT);
        assert_eq!(blank.icon_theme, None);
    }

    /// Makes [`load_child`] check the theme it loads.
    const LOAD_CHILD: &str = "SKARN_FILE_CHOOSER_TEST_THEME_CHILD";

    /// [`Theme::load`] finds Skarn's config in `$XDG_CONFIG_HOME/skarn`, in a child process:
    /// this test binary run again on [`load_child`] alone, whose environment names a temporary
    /// directory (setting variables in this process would race the other tests).
    #[test]
    fn the_config_is_found_in_xdg_config_home() {
        let config_home = tempfile::tempdir().unwrap();
        let dir = config_home.path().join("skarn");
        fs::create_dir(&dir).unwrap();
        fs::write(
            dir.join("config.toml"),
            "[decorations]\nactive_border = \"#123456\"\n",
        )
        .unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["theme::tests::load_child", "--exact", "--ignored"])
            .env(LOAD_CHILD, "1")
            .env("XDG_CONFIG_HOME", config_home.path())
            .env("HOME", "/nonexistent")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
    }

    #[test]
    #[ignore = "the child process of the_config_is_found_in_xdg_config_home"]
    fn load_child() {
        if std::env::var_os(LOAD_CHILD).is_none() {
            return;
        }
        let config_home = PathBuf::from(std::env::var_os("XDG_CONFIG_HOME").unwrap());
        assert_eq!(config_file(), Some(config_home.join("skarn/config.toml")));
        assert_eq!(Theme::load().accent, Color::from_rgb8(0x12, 0x34, 0x56));
    }
}
