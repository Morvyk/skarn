//! GTK applications that draw their own titlebars (client-side decorations: GNOME's
//! applications, Firefox with its own titlebar, anything on libadwaita) take the titlebar's
//! buttons from one GNOME setting, `org.gnome.desktop.wm.preferences button-layout`. Its default
//! is GNOME's taste, a close button alone (`appmenu:close`), and nothing in a session without
//! GNOME or KDE ever changes it, so such windows could be closed and nothing else. Skarn tells
//! every client it can minimize and maximize (`xdg_toplevel.wm_capabilities`), which GTK takes
//! as leave to show the buttons the setting names, not as a reason to show more.
//!
//! KDE solves it by writing its own layout into that setting (kde-gtk-config), and so does
//! Skarn: `[general] gtk_button_layout` (by default what Skarn's own titlebars have: the window's
//! icon at the start; minimize, maximize and close at the end) is set with `gsettings` when Skarn
//! starts and whenever the key changes. GTK 3 reads the setting itself and GTK 4 through the
//! settings portal, both live, so running applications follow at once.
//!
//! * The setting is the user's, in dconf: it stays when Skarn exits, as KDE's does, and another
//!   desktop that manages it writes its own over it. `""` makes Skarn leave it alone, and
//!   `gsettings reset org.gnome.desktop.wm.preferences button-layout` restores GNOME's default.
//! * It is read first and written only when it differs, off the main thread: `gsettings` talks
//!   to dconf over D-Bus, and the compositor never waits for either.
//! * Without `gsettings` (glib2) or the schema (gsettings-desktop-schemas) nothing happens but a
//!   line in the log: GTK then has its built-in layout, which shows every button.
//! * Headless Skarn (the end-to-end suite) and the unit tests never run it: it is a setting of
//!   the person's session, not of a compositor under test (as `export_environment`, 04 TD4).
//! * X11 applications take the layout from XSETTINGS, which Skarn does not serve; without one
//!   GTK uses its built-in layout there, with every button.

use std::process::{Command, Stdio};

use tracing::{debug, info};

use crate::{config::GeneralConfig, state::Skarn};

/// The GNOME schema and key GTK takes its titlebar buttons from.
const SCHEMA: &str = "org.gnome.desktop.wm.preferences";
const KEY: &str = "button-layout";

/// What a change of `[general] gtk_button_layout` asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Wish {
    /// It is what was last applied: nothing to do.
    Same,
    /// It is empty: GTK's setting is left as it is.
    Leave,
    /// Headless: never touched.
    Headless,
    /// Set GTK's setting to this layout (unless it is that already).
    Set(String),
}

/// What to do when the config asks for `wanted` and `applied` was last applied.
pub fn wish(applied: Option<&str>, wanted: &str, headless: bool) -> Wish {
    if applied == Some(wanted) {
        Wish::Same
    } else if wanted.is_empty() {
        Wish::Leave
    } else if headless {
        Wish::Headless
    } else {
        Wish::Set(wanted.to_owned())
    }
}

/// The layout in what `gsettings get` printed (`'appmenu:close'` and a newline): the string
/// between its quotes. `None` for anything else.
pub fn printed_layout(output: &str) -> Option<&str> {
    let text = output.trim();
    let quote = text.chars().next().filter(|c| matches!(c, '\'' | '"'))?;
    text.strip_prefix(quote)?.strip_suffix(quote)
}

/// Runs `gsettings` with `args`, without a terminal; its output, or why there is none.
fn gsettings(args: &[&str]) -> Result<String, String> {
    let output = Command::new("gsettings")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|err| format!("gsettings does not run ({err})"))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
    }
}

/// Sets GTK's titlebar buttons to `layout` unless they are that already. Blocks on `gsettings`:
/// for a thread of its own.
fn set_layout(layout: &str) {
    match gsettings(&["get", SCHEMA, KEY]) {
        Ok(output) if printed_layout(&output) == Some(layout) => {
            debug!(layout, "GTK's titlebar buttons are Skarn's already");
        }
        Ok(output) => match gsettings(&["set", SCHEMA, KEY, layout]) {
            Ok(_) => info!(
                layout,
                before = printed_layout(&output).unwrap_or_default(),
                "GTK's titlebar buttons set ([general] gtk_button_layout)"
            ),
            Err(why) => info!("GTK's titlebar buttons are left as they are: {why}"),
        },
        // No gsettings, no schema, no D-Bus: GTK has its built-in layout.
        Err(why) => debug!("GTK's titlebar buttons are left as they are: {why}"),
    }
}

impl Skarn {
    /// Applies `[general] gtk_button_layout` (see the module documentation): at startup and on
    /// every reload, and it does something only when the key changed since the last time.
    pub(crate) fn apply_gtk_config(&mut self, general: &GeneralConfig) {
        let wanted = general.gtk_button_layout.as_str();
        let wish = wish(self.gtk_button_layout.as_deref(), wanted, self.backend.is_headless());
        if wish == Wish::Same {
            return;
        }
        self.gtk_button_layout = Some(wanted.to_owned());
        match wish {
            Wish::Same => {}
            Wish::Leave => debug!("[general] gtk_button_layout is empty: GTK's titlebar buttons are left alone"),
            Wish::Headless => debug!("headless: [general] gtk_button_layout is ignored"),
            // Never from a test: the setting is the person's own (see the module documentation).
            Wish::Set(_) if cfg!(test) => {}
            Wish::Set(layout) => {
                let spawned = std::thread::Builder::new()
                    .name("skarn-gtk-layout".into())
                    .spawn(move || set_layout(&layout));
                if let Err(err) = spawned {
                    debug!("GTK's titlebar buttons are left as they are: no thread ({err})");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{parse, Config, GtkButtonLayout};

    #[test]
    fn the_default_layout_is_the_one_of_skarn_s_own_titlebars() {
        let general = Config::default().general;
        assert_eq!(general.gtk_button_layout.as_str(), "icon:minimize,maximize,close");
        assert_eq!(parse("[general]\n").unwrap().general.gtk_button_layout, GtkButtonLayout::default());
        // It is written back as the string it was read from.
        let json = serde_json::to_value(&general).unwrap();
        assert_eq!(json["gtk_button_layout"], "icon:minimize,maximize,close");
    }

    #[test]
    fn a_layout_is_two_lists_of_gtk_s_names() {
        let layout = |text: &str| {
            parse(&format!("[general]\ngtk_button_layout = \"{text}\"\n"))
                .map(|config| config.general.gtk_button_layout.as_str().to_owned())
        };
        for good in [
            "icon:minimize,maximize,close",
            ":minimize,maximize,close",
            "close,minimize,maximize:",
            "appmenu:close",
            "menu:close",
            ":",
            // Empty: Skarn leaves GTK's setting alone.
            "",
        ] {
            assert_eq!(layout(good).as_deref(), Ok(good), "{good:?}");
        }
        let err = layout("icon:minimise,close").unwrap_err();
        assert!(
            err.contains("unknown titlebar button \"minimise\"") && err.starts_with("line 2, column 21"),
            "{err}"
        );
        // One `:` and no other punctuation, so nothing but names can reach gsettings.
        for bad in [
            "minimize,maximize,close",
            "icon:close:menu",
            "icon: close",
            "icon:close,",
            "icon:,close",
            "icon:close;rm",
            "'icon:close'",
            "--help:",
        ] {
            assert!(layout(bad).is_err(), "{bad:?} is refused");
        }
        assert!(parse("[general]\ngtk_button_layout = true\n").is_err());
    }

    #[test]
    fn the_setting_is_written_when_the_key_changed_and_never_headless() {
        let skarn = GtkButtonLayout::SKARN;
        // The first apply (startup) sets it.
        assert_eq!(wish(None, skarn, false), Wish::Set(skarn.to_owned()));
        // The same value again (every reload calls) does nothing.
        assert_eq!(wish(Some(skarn), skarn, false), Wish::Same);
        // Another value sets that one.
        assert_eq!(wish(Some(skarn), ":close", false), Wish::Set(":close".to_owned()));
        // Empty leaves GTK's setting as it is, at startup and on a reload.
        assert_eq!(wish(None, "", false), Wish::Leave);
        assert_eq!(wish(Some(skarn), "", false), Wish::Leave);
        assert_eq!(wish(Some(""), "", false), Wish::Same);
        // Headless Skarn never touches it.
        assert_eq!(wish(None, skarn, true), Wish::Headless);
        assert_eq!(wish(None, "", true), Wish::Leave);
    }

    #[test]
    fn what_gsettings_prints_is_read_between_its_quotes() {
        assert_eq!(printed_layout("'appmenu:close'\n"), Some("appmenu:close"));
        assert_eq!(printed_layout("'icon:minimize,maximize,close'"), Some("icon:minimize,maximize,close"));
        assert_eq!(printed_layout("\":close\"\n"), Some(":close"));
        assert_eq!(printed_layout("''\n"), Some(""));
        assert_eq!(printed_layout(""), None);
        assert_eq!(printed_layout("No such schema"), None);
        assert_eq!(printed_layout("'"), None);
    }

    /// The whole compositor: applying the config records the layout and, in a test, runs
    /// nothing; a reload with another value records that one.
    #[test]
    fn applying_the_config_records_the_layout() {
        use crate::input::seat_tests::Harness;

        let Some(mut harness) = Harness::new() else {
            return;
        };
        let config = Config::default();
        harness.state.apply_config(&config);
        assert_eq!(harness.state.gtk_button_layout.as_deref(), Some(GtkButtonLayout::SKARN));
        let mut left = config.clone();
        left.general.gtk_button_layout = GtkButtonLayout::new("close,minimize,maximize:").unwrap();
        harness.state.apply_config(&left);
        assert_eq!(harness.state.gtk_button_layout.as_deref(), Some("close,minimize,maximize:"));
        let mut none = config;
        none.general.gtk_button_layout = GtkButtonLayout::new("").unwrap();
        harness.state.apply_config(&none);
        assert_eq!(harness.state.gtk_button_layout.as_deref(), Some(""));
    }
}
