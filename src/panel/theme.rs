//! The panel's palette and type scale (02 §3.2, 03 §1.4 and C7, contract A4).
//!
//! The colours are `[decorations]` keys: `accent` (shared with the dialogs) and the fourteen
//! `panel_*` ones, whose Breeze Dark defaults are [`DecorationsConfig`]'s. Unlike the dialogs'
//! [`Theme::new`], which makes its cards opaque, the panel keeps every colour's alpha: the bar and
//! the popups are translucent over the desktop. Two are held where they must be: a popup stays
//! legible (its background at 90 % or more) and the desktop colour is the back of the scene
//! (opaque).
//!
//! The family, the size and the bar's height are `[panel]`'s. The type scale is the port's
//! sizes at a 13 px font, scaled with `font_size`; the widgets take the kit's [`Theme`] built from
//! it ([`PanelTheme::kit`]), so every widget of the kit draws in either palette.

use crate::{
    decor::{DecorationsConfig, Rgba},
    effects::{config::BlurSetting, PanelEffects},
    panel::{
        config::{PanelConfig, PanelPosition},
        host::BarShape,
    },
    shadows::ShadowLook,
    ui::kit::{Font, FontFamily, Theme, LINE_HEIGHT_SCALE},
};

/// The least alpha of `panel_popup_background`: 90 %.
const POPUP_MIN_ALPHA: u8 = 230;

/// The least alpha of `panel_popup_background` while a `[panel.effects]` table blurs the popups:
/// 40 %. The HDR blending reason for the 90 % ([`POPUP_MIN_ALPHA`]) is the desktop showing
/// through; with blur it is the backdrop that shows, which is what the user asked to see.
const POPUP_BLURRED_MIN_ALPHA: u8 = 102;

/// The size the port's type scale is written for (`common/Theme.qml`'s `fontSize: 13`).
const BASE_SIZE: f32 = 13.0;

/// The text styles of the panel (03 C7).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PanelText {
    /// Secondary lines, ages, the calendar's week numbers: 11 at 13.
    Caption,
    /// Running text, the clock, labels: the font size.
    Body,
    /// Names and headings in a card: the font size, bold.
    Strong,
    /// A popup's title: 16 at 13, bold.
    Title,
    /// The bar's Nerd Font icons: 16 at 13.
    Glyph,
    /// Icons inside rows and buttons: 14 at 13.
    GlyphSmall,
    /// The big numbers (20, 22, 30, 56 and 120 in the port), given at 13 and scaled the same way.
    Display(u16),
}

/// The panel's colours by 03 §1.4's names, its font and the bar's height.
#[derive(Clone, Debug, PartialEq)]
pub struct PanelTheme {
    /// The bar: `panel_background`.
    pub bar: Rgba,
    /// Popups, toasts, menus: `panel_popup_background`, at least 90 % opaque (40 % while `[panel.effects]` blurs popups).
    pub popup: Rgba,
    /// Cards, tiles, fields: `panel_card`.
    pub card: Rgba,
    /// A hovered card or button: `panel_card_hover`.
    pub card_hover: Rgba,
    /// A selection, an open button, the current tab: `panel_card_active`.
    pub card_active: Rgba,
    /// The bar's top line and card edges: `panel_border`.
    pub border: Rgba,
    /// Dividers and tracks: `panel_divider`.
    pub divider: Rgba,
    /// Text: `panel_text`.
    pub text: Rgba,
    /// Secondary text: `panel_subtext`.
    pub subtext: Rgba,
    /// Progress, today, focus rings, the current workspace: `accent` (A4, shared with the
    /// dialogs).
    pub accent: Rgba,
    /// Text on the accent: `panel_on_accent`.
    pub on_accent: Rgba,
    /// Danger, urgency, errors: `panel_negative`.
    pub negative: Rgba,
    /// Warnings, stale data: `panel_neutral`.
    pub neutral: Rgba,
    /// Success: `panel_positive`.
    pub positive: Rgba,
    /// Behind the wallpaper and the lock screen: `panel_desktop`, opaque.
    pub desktop: Rgba,
    /// `[panel] font`.
    pub font_family: String,
    /// `[panel] font_size`, logical pixels.
    pub font_size: f32,
    /// `[panel] height`, logical pixels: the bar's thickness.
    pub bar_height: i32,
    /// `[panel] position`: the edge of the output the bar is along.
    pub bar_edge: PanelPosition,
    /// `[shadows] panel`, `panel_size` and `panel_opacity`: what the bar, the popups, the menus
    /// and the toasts cast ([`ShadowLook::of_panel`]). The host sets it from the config
    /// ([`PanelTheme::with_shadows`]); a theme built without it has the default look.
    pub shadows: ShadowLook,
    /// `[panel] floating`: the bar is a rounded card inside its strip.
    pub bar_floating: bool,
    /// `[panel] margin`, logical pixels; 0 while the bar is docked.
    pub bar_margin: i32,
    /// `[panel] radius` (else `[decorations] corner_radius`), logical pixels; 0 while the bar is docked.
    pub bar_radius: i32,
    /// Bumped by whoever rebuilds the theme when anything in it changed; the kit's caches and
    /// the host's layouts key on it.
    pub generation: u64,
}

/// Whether a `[panel.effects]` table switches blur on for a surface that is drawn with the popup
/// background: any table but the bar's and the lock screen's (a `[[panel_rule]]` lives outside
/// `[panel]` and does not lift the clamp, effects contract §6.3).
fn blurs_popups(effects: &PanelEffects) -> bool {
    effects
        .tables()
        .into_iter()
        .any(|(name, table)| !matches!(name, "bar" | "lock") && table.blur == Some(BlurSetting::On))
}

impl Default for PanelTheme {
    fn default() -> Self {
        PanelTheme::from_config(&DecorationsConfig::default(), &PanelConfig::default(), 0)
    }
}

impl PanelTheme {
    /// The theme of `decorations` and `panel`, as generation `generation`.
    pub fn from_config(decorations: &DecorationsConfig, panel: &PanelConfig, generation: u64) -> Self {
        let popup = decorations.panel_popup_background;
        let least = if blurs_popups(&panel.effects) {
            POPUP_BLURRED_MIN_ALPHA
        } else {
            POPUP_MIN_ALPHA
        };
        PanelTheme {
            bar: decorations.panel_background,
            popup: popup.with_alpha(popup.a.max(least)),
            card: decorations.panel_card,
            card_hover: decorations.panel_card_hover,
            card_active: decorations.panel_card_active,
            border: decorations.panel_border,
            divider: decorations.panel_divider,
            text: decorations.panel_text,
            subtext: decorations.panel_subtext,
            accent: decorations.accent,
            on_accent: decorations.panel_on_accent,
            negative: decorations.panel_negative,
            neutral: decorations.panel_neutral,
            positive: decorations.panel_positive,
            desktop: decorations.panel_desktop.with_alpha(255),
            font_family: panel.font.trim().to_owned(),
            // Checked when read (8 ..= 32); a theme built by hand must not break layout maths.
            font_size: if panel.font_size.is_finite() {
                panel.font_size.clamp(8.0, 32.0)
            } else {
                BASE_SIZE
            },
            bar_height: panel.height.clamp(32, 96) as i32,
            bar_edge: panel.position,
            shadows: ShadowLook::PANEL,
            bar_floating: panel.floating,
            bar_margin: if panel.floating { panel.margin.min(64) as i32 } else { 0 },
            bar_radius: if panel.floating {
                panel.radius.unwrap_or(decorations.corner_radius.max(0) as u32).min(64) as i32
            } else {
                0
            },
            generation,
        }
    }

    /// The theme with the shadows `[shadows]` asks of the panel.
    pub fn with_shadows(self, shadows: ShadowLook) -> PanelTheme {
        PanelTheme { shadows, ..self }
    }

    /// The default theme with the bar docked: the tests that count the strip's pixels.
    #[cfg(test)]
    pub fn docked() -> PanelTheme {
        PanelTheme {
            bar_floating: false,
            bar_margin: 0,
            bar_radius: 0,
            ..PanelTheme::default()
        }
    }

    /// The bar's shape: where its strip and card are on an output.
    pub fn bar_shape(&self) -> BarShape {
        BarShape {
            height: self.bar_height,
            margin: self.bar_margin,
            radius: self.bar_radius,
            floating: self.bar_floating,
            edge: self.bar_edge,
        }
    }

    /// Whether the bar is a column (along the left or the right edge): its items stack.
    pub fn bar_vertical(&self) -> bool {
        self.bar_edge.vertical()
    }

    /// Whether `other` draws differently from `self`: everything but the generation, which the
    /// owner bumps when this says so.
    pub fn differs(&self, other: &PanelTheme) -> bool {
        PanelTheme {
            generation: other.generation,
            ..self.clone()
        } != *other
    }

    /// The font of `style`: the port's size at 13 px scaled with `font_size` and rounded to a
    /// whole pixel, so text lines up the same way at every size.
    pub fn font(&self, style: PanelText) -> Font {
        let (base, bold, family) = match style {
            PanelText::Caption => (11.0, false, FontFamily::Panel),
            PanelText::Body => (BASE_SIZE, false, FontFamily::Panel),
            PanelText::Strong => (BASE_SIZE, true, FontFamily::Panel),
            PanelText::Title => (16.0, true, FontFamily::Panel),
            PanelText::Glyph => (16.0, false, FontFamily::Glyphs),
            PanelText::GlyphSmall => (14.0, false, FontFamily::Glyphs),
            PanelText::Display(size) => (f32::from(size), false, FontFamily::Panel),
        };
        Font {
            size: (self.font_size * base / BASE_SIZE).round().max(1.0),
            bold,
            family,
        }
    }

    /// The height of one line of `style`: the size times 1.25, rounded up, as the kit's
    /// [`Theme::line`] and the text renderer.
    pub fn line(&self, style: PanelText) -> i32 {
        (self.font(style).size * LINE_HEIGHT_SCALE).ceil().max(1.0) as i32
    }

    /// The kit's theme for the panel's widgets.
    pub fn kit(&self) -> Theme {
        Theme::panel(self, self.generation)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_panel_is_breeze_dark_with_its_alphas() {
        let theme = PanelTheme::default();
        assert_eq!(theme.bar, Rgba::rgba(0x20, 0x23, 0x26, 0xf0));
        assert_eq!(theme.popup, Rgba::rgba(0x20, 0x23, 0x26, 0xf5));
        assert_eq!(theme.card, Rgba::rgba(0xff, 0xff, 0xff, 0x0d));
        assert_eq!(theme.card_active, Rgba::rgba(0x3d, 0xae, 0xe9, 0x40));
        assert_eq!(theme.accent, Rgba::rgb(0x3d, 0xae, 0xe9));
        assert_eq!(theme.on_accent, Rgba::rgb(0x1b, 0x1e, 0x20));
        assert_eq!(theme.desktop, Rgba::rgb(0x1b, 0x1e, 0x20));
        assert_eq!(theme.font_family, "JetBrainsMono Nerd Font");
        assert_eq!((theme.font_size, theme.bar_height), (13.0, 46));
    }

    #[test]
    fn the_accent_is_shared_and_two_colours_are_held() {
        let decorations = DecorationsConfig {
            accent: Rgba::rgb(1, 2, 3),
            active_border: Rgba::rgb(9, 9, 9),
            panel_popup_background: Rgba::rgba(10, 20, 30, 0x40),
            panel_desktop: Rgba::rgba(5, 6, 7, 0),
            panel_background: Rgba::rgba(10, 20, 30, 0x10),
            ..DecorationsConfig::default()
        };
        let theme = PanelTheme::from_config(&decorations, &PanelConfig::default(), 3);
        assert_eq!(theme.accent, Rgba::rgb(1, 2, 3), "accent, not active_border (A4)");
        assert_eq!(theme.popup, Rgba::rgba(10, 20, 30, 230), "a popup stays 90 % opaque");
        assert_eq!(theme.desktop, Rgba::rgb(5, 6, 7), "the desktop is opaque");
        assert_eq!(theme.bar, Rgba::rgba(10, 20, 30, 0x10), "the bar keeps its alpha");
        // An opaque popup background stays as it is.
        let opaque = DecorationsConfig {
            panel_popup_background: Rgba::rgb(1, 1, 1),
            ..DecorationsConfig::default()
        };
        assert_eq!(
            PanelTheme::from_config(&opaque, &PanelConfig::default(), 0).popup,
            Rgba::rgb(1, 1, 1)
        );
    }

    #[test]
    fn a_blurred_popup_table_lowers_the_popup_clamp_to_forty_percent() {
        let decorations = DecorationsConfig {
            panel_popup_background: Rgba::rgba(10, 20, 30, 0x20),
            ..DecorationsConfig::default()
        };
        let popup = |effects: &str| {
            let panel = PanelConfig {
                effects: toml::from_str(effects).unwrap(),
                ..PanelConfig::default()
            };
            PanelTheme::from_config(&decorations, &panel, 0).popup.a
        };
        assert_eq!(popup(""), 230, "no blur: 90 %");
        // Any table for what is drawn with the popup background lifts it, to 40 % at least.
        for table in ["popups", "menus", "covers", "all", "toast", "tooltip", "launcher", "tray_menu"] {
            assert_eq!(popup(&format!("[{table}]\nblur = true\n")), 102, "{table}");
        }
        // Not the bar's or the lock screen's, not blur off, not opacity.
        for other in [
            "[bar]\nblur = true\n",
            "[lock]\nopacity = 0.5\n",
            "[popups]\nblur = false\n",
            "[popups]\nopacity = 0.5\n",
        ] {
            assert_eq!(popup(other), 230, "{other}");
        }
        // A popup background above the floor is left as it is.
        let clear = DecorationsConfig {
            panel_popup_background: Rgba::rgba(10, 20, 30, 0x80),
            ..DecorationsConfig::default()
        };
        let panel = PanelConfig {
            effects: toml::from_str("[popups]\nblur = true\n").unwrap(),
            ..PanelConfig::default()
        };
        assert_eq!(PanelTheme::from_config(&clear, &panel, 0).popup.a, 0x80);
    }

    #[test]
    fn the_type_scale_follows_the_font_size() {
        let theme = PanelTheme::default();
        let size = |style| theme.font(style).size;
        assert_eq!(
            [
                size(PanelText::Caption),
                size(PanelText::Body),
                size(PanelText::Title),
                size(PanelText::Glyph),
                size(PanelText::GlyphSmall),
                size(PanelText::Display(56)),
            ],
            [11.0, 13.0, 16.0, 16.0, 14.0, 56.0]
        );
        assert_eq!(theme.font(PanelText::Body).family, FontFamily::Panel);
        assert_eq!(theme.font(PanelText::Glyph).family, FontFamily::Glyphs);
        assert!(theme.font(PanelText::Strong).bold && !theme.font(PanelText::Body).bold);
        // 13 * 1.25 = 16.25: 17 px lines, as the dialogs'.
        assert_eq!(theme.line(PanelText::Body), 17);
        assert_eq!(theme.line(PanelText::Caption), 14);

        // At 16 px everything grows by 16/13, rounded to whole pixels.
        let panel = PanelConfig {
            font_size: 16.0,
            ..PanelConfig::default()
        };
        let big = PanelTheme::from_config(&DecorationsConfig::default(), &panel, 0);
        assert_eq!(big.font(PanelText::Caption).size, 14.0);
        assert_eq!(big.font(PanelText::Title).size, 20.0);
        assert_eq!(big.font(PanelText::Display(120)).size, 148.0);
    }

    #[test]
    fn the_kit_theme_keeps_the_panel_translucent() {
        let theme = PanelTheme {
            generation: 9,
            ..PanelTheme::default()
        };
        let kit = theme.kit();
        assert_eq!(kit.card, theme.popup);
        assert_eq!(kit.tile, theme.card, "cards keep their 5 %");
        assert_eq!(kit.hover, theme.card_hover);
        assert_eq!(kit.active, theme.card_active);
        assert_eq!(kit.danger, theme.negative);
        assert_eq!(kit.warning, theme.neutral);
        assert_eq!((kit.radius, kit.control_radius), (6, 4));
        assert_eq!(kit.family, FontFamily::Panel);
        assert_eq!(kit.generation, 9);
        assert_eq!(kit.font(crate::ui::kit::TextStyle::Body).family, FontFamily::Panel);
    }

    #[test]
    fn only_a_visible_change_differs() {
        let theme = PanelTheme::default();
        let bumped = PanelTheme {
            generation: 5,
            ..theme.clone()
        };
        assert!(!theme.differs(&bumped));
        let bigger = PanelTheme {
            bar_height: 50,
            ..theme.clone()
        };
        assert!(theme.differs(&bigger));
    }
}
