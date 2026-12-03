//! Shadows (`[shadows]`): whether the panel's surfaces and the windows cast one, which kind, how
//! far it spreads and how dark it is.
//!
//! Two things cast shadows, and each has its own three keys:
//!
//! * **The panel** (`panel`, `panel_size`, `panel_opacity`): the floating bar, popups, menus and
//!   toasts. Each surface asks for one of the host's presets
//!   ([`ShadowStyle`](crate::panel::host::ShadowStyle): the popups', the bar's, the toasts'), and
//!   the look turns that into what is drawn ([`ShadowLook::of_panel`]) when the surface is
//!   painted, so no opener knows the setting and a reload restyles what is open. The defaults
//!   draw exactly the presets.
//! * **Windows** (`windows`, `windows_size`, `windows_opacity`), off by default: the windows
//!   Skarn draws a titlebar for ([`ShadowLook::of_window`]). A window that draws its own titlebar
//!   draws its own shadow too, in its own surface, and gets none from Skarn; neither does a
//!   maximized or a fullscreen window, which has nothing around it to cast one on.
//!
//! A kind is `"drop"` (cast downwards: the shadow's box is moved down by a third of its size, as
//! light from above), `"even"` (the same on every side: no offset) or `"off"`. The size is the
//! blur's standard deviation in logical pixels (a shadow is visible to about twice that), the
//! opacity how dark it is where the surface covers it fully.
//!
//! No shadow is drawn under the surface that casts it (the hole of
//! [`Prim::Shadow`](crate::ui::kit::Prim::Shadow)), so a translucent window or bar does not show
//! its own shadow through itself, and the renderer draws every shadow analytically: no texture,
//! whatever its size.

use serde::{de, Deserialize, Deserializer, Serialize, Serializer};

use crate::{decor::Rgba, panel::host::ShadowStyle};

/// The kinds of shadow.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum ShadowKind {
    /// None.
    Off,
    /// Cast downwards.
    #[default]
    Drop,
    /// The same on every side.
    Even,
}

impl ShadowKind {
    /// The config spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            ShadowKind::Off => "off",
            ShadowKind::Drop => "drop",
            ShadowKind::Even => "even",
        }
    }
}

/// The least and the most a shadow's size may be, logical pixels.
pub const SIZE_RANGE: std::ops::RangeInclusive<u32> = 2..=64;

fn size<'de, D: Deserializer<'de>>(deserializer: D, key: &str) -> Result<u32, D::Error> {
    let value = u32::deserialize(deserializer)?;
    if SIZE_RANGE.contains(&value) {
        Ok(value)
    } else {
        Err(de::Error::custom(format!(
            "{key} {value} is outside {} ..= {}",
            SIZE_RANGE.start(),
            SIZE_RANGE.end()
        )))
    }
}

fn opacity<'de, D: Deserializer<'de>>(deserializer: D, key: &str) -> Result<f32, D::Error> {
    let value = f32::deserialize(deserializer)?;
    if (0.0..=1.0).contains(&value) {
        Ok(value)
    } else {
        Err(de::Error::custom(format!("{key} {value} is outside 0 ..= 1")))
    }
}

fn panel_size<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u32, D::Error> {
    size(deserializer, "panel_size")
}

fn windows_size<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u32, D::Error> {
    size(deserializer, "windows_size")
}

fn panel_opacity<'de, D: Deserializer<'de>>(deserializer: D) -> Result<f32, D::Error> {
    opacity(deserializer, "panel_opacity")
}

fn windows_opacity<'de, D: Deserializer<'de>>(deserializer: D) -> Result<f32, D::Error> {
    opacity(deserializer, "windows_opacity")
}

/// Serialises an `f32` as the shortest decimal that reads back to it (`0.4`, not the widened
/// `0.4000000059604645`), for `config-get` and the settings.
fn short<S: Serializer>(value: &f32, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_f64(value.to_string().parse().unwrap_or(f64::from(*value)))
}

/// `[shadows]` (see the module documentation).
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct ShadowsConfig {
    /// The shadow of the panel's floating bar, popups, menus and toasts.
    pub panel: ShadowKind,
    /// Its size: the blur of a popup's shadow in logical pixels, 2 ..= 64. The bar's and the
    /// toasts' are two thirds of it.
    #[serde(deserialize_with = "panel_size")]
    pub panel_size: u32,
    /// How dark it is, 0 ..= 1.
    #[serde(deserialize_with = "panel_opacity", serialize_with = "short")]
    pub panel_opacity: f32,
    /// The shadow of the windows Skarn draws a titlebar for.
    pub windows: ShadowKind,
    /// Its size: the blur in logical pixels, 2 ..= 64.
    #[serde(deserialize_with = "windows_size")]
    pub windows_size: u32,
    /// How dark it is, 0 ..= 1.
    #[serde(deserialize_with = "windows_opacity", serialize_with = "short")]
    pub windows_opacity: f32,
}

impl Default for ShadowsConfig {
    fn default() -> Self {
        ShadowsConfig {
            panel: ShadowLook::PANEL.kind,
            panel_size: ShadowLook::PANEL.size as u32,
            panel_opacity: ShadowLook::PANEL.opacity,
            windows: ShadowKind::Off,
            windows_size: 20,
            windows_opacity: 0.4,
        }
    }
}

impl ShadowsConfig {
    /// The look of the panel's shadows.
    pub fn panel_look(&self) -> ShadowLook {
        ShadowLook {
            kind: self.panel,
            size: self.panel_size as f32,
            opacity: self.panel_opacity,
        }
    }

    /// The look of the windows' shadows.
    pub fn windows_look(&self) -> ShadowLook {
        ShadowLook {
            kind: self.windows,
            size: self.windows_size as f32,
            opacity: self.windows_opacity,
        }
    }

    /// For `--check-config`.
    pub fn describe(&self) -> String {
        format!(
            "panel={} panel_size={} panel_opacity={} windows={} windows_size={} windows_opacity={}",
            self.panel.as_str(),
            self.panel_size,
            self.panel_opacity,
            self.windows.as_str(),
            self.windows_size,
            self.windows_opacity
        )
    }
}

/// One of the two looks of `[shadows]`: a kind, a size (the blur, logical pixels) and an opacity.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShadowLook {
    pub kind: ShadowKind,
    pub size: f32,
    pub opacity: f32,
}

impl ShadowLook {
    /// The panel's default: with it every preset is drawn as it is.
    pub const PANEL: ShadowLook = ShadowLook {
        kind: ShadowKind::Drop,
        size: 12.0,
        opacity: 0.4,
    };

    /// No shadow.
    pub const OFF: ShadowLook = ShadowLook {
        kind: ShadowKind::Off,
        size: 12.0,
        opacity: 0.4,
    };

    /// The colour of a shadow this dark: black at the look's opacity.
    fn color(&self) -> Rgba {
        let alpha = if self.opacity.is_finite() {
            self.opacity.clamp(0.0, 1.0)
        } else {
            0.0
        };
        Rgba::rgba(0, 0, 0, (alpha * 255.0).round() as u8)
    }

    /// What a panel surface that asks for `preset` casts under this look; `None` for no shadow.
    /// The preset's blur and offset are those of the default size ([`ShadowLook::PANEL`]) and
    /// grow with the size; an even shadow has no offset; the colour is the look's.
    pub fn of_panel(&self, preset: ShadowStyle) -> Option<ShadowStyle> {
        let factor = self.size / ShadowLook::PANEL.size;
        let grown = |length: i32| (length as f32 * factor).round() as i32;
        let offset = match self.kind {
            ShadowKind::Off => return None,
            ShadowKind::Drop => (grown(preset.offset.0), grown(preset.offset.1)),
            ShadowKind::Even => (0, 0),
        };
        Some(ShadowStyle {
            blur: preset.blur * factor,
            offset,
            color: self.color(),
            ..preset
        })
    }

    /// What a window whose frame has corners of `radius` (logical pixels) casts under this look;
    /// `None` for no shadow. A drop shadow is cast a third of its size downwards, as a popup's is.
    pub fn of_window(&self, radius: f32) -> Option<ShadowStyle> {
        let offset = match self.kind {
            ShadowKind::Off => return None,
            ShadowKind::Drop => (0, (self.size / 3.0).round() as i32),
            ShadowKind::Even => (0, 0),
        };
        Some(ShadowStyle {
            blur: self.size,
            spread: 0,
            offset,
            color: self.color(),
            radii: [radius.max(0.0); 4],
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{parse, Config};

    #[test]
    fn the_defaults_are_the_panel_s_shadows_as_they_were_and_no_window_shadows() {
        let shadows = Config::default().shadows;
        assert_eq!(
            shadows,
            ShadowsConfig {
                panel: ShadowKind::Drop,
                panel_size: 12,
                panel_opacity: 0.4,
                windows: ShadowKind::Off,
                windows_size: 20,
                windows_opacity: 0.4,
            }
        );
        assert_eq!(parse("").unwrap().shadows, shadows);
        assert_eq!(parse("[shadows]\n").unwrap().shadows, shadows);
        assert_eq!(shadows.panel_look(), ShadowLook::PANEL);
        // With the default look every preset is drawn exactly as it is: nothing changes for a
        // config without `[shadows]`.
        for preset in [ShadowStyle::POPUP, ShadowStyle::TOAST, ShadowStyle::bar(14.0), ShadowStyle::bar(0.0)] {
            assert_eq!(ShadowLook::PANEL.of_panel(preset), Some(preset));
        }
        // And no window casts one.
        assert_eq!(shadows.windows_look().of_window(6.0), None);
        assert_eq!(
            shadows.describe(),
            "panel=drop panel_size=12 panel_opacity=0.4 windows=off windows_size=20 windows_opacity=0.4"
        );
        // Written back as short decimals.
        let json = serde_json::to_value(&shadows).unwrap();
        assert_eq!(json["panel_opacity"], 0.4);
        assert_eq!(json["windows"], "off");
    }

    #[test]
    fn the_keys_parse_and_are_bounded() {
        let config = parse(
            "[shadows]\npanel = \"even\"\npanel_size = 20\npanel_opacity = 0.25\nwindows = \"drop\"\nwindows_size = 32\nwindows_opacity = 0.6\n",
        )
        .unwrap();
        assert_eq!(
            config.shadows,
            ShadowsConfig {
                panel: ShadowKind::Even,
                panel_size: 20,
                panel_opacity: 0.25,
                windows: ShadowKind::Drop,
                windows_size: 32,
                windows_opacity: 0.6,
            }
        );
        let error = |text: &str| parse(text).unwrap_err();
        assert!(error("[shadows]\npanel = \"glow\"\n").contains("unknown variant"));
        assert_eq!(
            error("[shadows]\nwindows_size = 1\n"),
            "line 2, column 16: windows_size 1 is outside 2 ..= 64"
        );
        assert!(error("[shadows]\npanel_size = 65\n").contains("panel_size 65 is outside 2 ..= 64"));
        assert!(error("[shadows]\npanel_opacity = 1.5\n").contains("panel_opacity 1.5 is outside 0 ..= 1"));
        assert!(error("[shadows]\nwindows_opacity = -0.1\n").contains("windows_opacity"));
        assert!(error("[shadows]\nwindows_opacity = nan\n").contains("windows_opacity"));
        assert!(error("[shadows]\nwindow = \"drop\"\n").contains("unknown field"));
        assert!(error("[shadows]\nwindows = true\n").starts_with("line 2"));
    }

    #[test]
    fn a_panel_look_scales_the_presets_and_an_even_one_has_no_offset() {
        let popup = ShadowStyle::POPUP;
        assert_eq!((popup.blur, popup.offset, popup.color.a), (12.0, (0, 4), 102));
        // Off: nothing, whatever is asked for.
        assert_eq!(ShadowLook::OFF.of_panel(popup), None);
        assert_eq!(ShadowLook::OFF.of_panel(ShadowStyle::bar(14.0)), None);
        // Twice the size: twice the blur and the offset, for every preset alike.
        let big = ShadowLook {
            size: 24.0,
            ..ShadowLook::PANEL
        };
        let drawn = big.of_panel(popup).unwrap();
        assert_eq!((drawn.blur, drawn.offset), (24.0, (0, 8)));
        let bar = big.of_panel(ShadowStyle::bar(14.0)).unwrap();
        assert_eq!((bar.blur, bar.offset, bar.radii), (16.0, (0, 4), [14.0; 4]));
        // Even: the same blur, no offset.
        let even = ShadowLook {
            kind: ShadowKind::Even,
            ..ShadowLook::PANEL
        };
        let drawn = even.of_panel(popup).unwrap();
        assert_eq!((drawn.blur, drawn.offset, drawn.radii), (12.0, (0, 0), popup.radii));
        // The opacity is the colour's alpha, black as before.
        let faint = ShadowLook {
            opacity: 0.2,
            ..ShadowLook::PANEL
        };
        assert_eq!(faint.of_panel(popup).unwrap().color, Rgba::rgba(0, 0, 0, 51));
        let none = ShadowLook {
            opacity: 0.0,
            ..ShadowLook::PANEL
        };
        assert_eq!(none.of_panel(popup).unwrap().color.a, 0);
    }

    #[test]
    fn a_window_s_shadow_follows_its_look_and_its_frame_s_corners() {
        let look = |kind| ShadowLook {
            kind,
            size: 20.0,
            opacity: 0.4,
        };
        assert_eq!(look(ShadowKind::Off).of_window(6.0), None);
        let drop = look(ShadowKind::Drop).of_window(6.0).unwrap();
        assert_eq!(
            (drop.blur, drop.spread, drop.offset, drop.radii, drop.color),
            (20.0, 0, (0, 7), [6.0; 4], Rgba::rgba(0, 0, 0, 102))
        );
        let even = look(ShadowKind::Even).of_window(0.0).unwrap();
        assert_eq!((even.blur, even.offset, even.radii), (20.0, (0, 0), [0.0; 4]));
        // A square frame, never a negative radius.
        assert_eq!(look(ShadowKind::Drop).of_window(-3.0).unwrap().radii, [0.0; 4]);
    }
}
