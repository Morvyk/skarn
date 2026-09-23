//! Shortcut triggers: the XDG spelling applications suggest, Skarn's chord syntax, and the rule
//! for what an application may grab.
//!
//! The XDG shortcuts specification writes a trigger as modifiers joined with `+` to one xkb
//! keysym name, the modifiers `SHIFT CTRL ALT NUM LOGO` (`CTRL+ALT+r`, `LOGO+SHIFT+p`). Skarn's
//! `[binds]` chords read the same, with Skarn's own modifier names beside them (`Super`, `Ctrl`,
//! `Alt`, `Shift`, case-insensitive), and Skarn parses either spelling: a suggestion passes
//! through with its modifiers spelled as Skarn does, in Skarn's order (Super, Ctrl, Alt, Shift),
//! and its key as the application named it. Skarn resolves the key name and answers with the
//! canonical form (the xkb name of the lower-case keysym), which is what the store keeps. `NUM`
//! makes a suggestion unusable, as Caps Lock does: chords ignore both locks, so a chord naming
//! one could never mean what it says.
//!
//! [`is_safe`] is `Chord::is_safe` of Skarn, applied here as defence in depth (D33, A5): a
//! trigger an application may hold needs Super, Ctrl or Alt, or a key that types nothing (F1–F24,
//! an `XF86` media or hardware key, Print, Pause or Scroll Lock). The application holding a
//! trigger gets its key and the focused client does not, so a trigger that types text would
//! make it a keylogger; Shift alone does not count, since `Shift+a` … `Shift+z` would swallow
//! every capital the user types. A modifier or lock key is never the key, whatever the
//! modifiers (`CTRL+Control_L`, `ALT+SHIFT+Shift_L`): a grab on one would swallow every press of
//! that modifier, and clients would lose it or keep it stuck. Skarn refuses such grabs
//! (`rejected(unsafe)`); the portal never suggests them in a dialog and never registers them from
//! a hand-edited store. Without xkb the portal knows keys by their names, so it recognises the
//! names Skarn's rule accepts and the names of the modifier keys (and a keysym given as a `0x`
//! number); a name it does not know counts as a key that types.

/// The longest trigger the portal handles, in bytes. Real chords are a few dozen bytes; this
/// keeps every request that carries triggers well inside a Wayland message.
pub const MAX_TRIGGER: usize = 256;

/// The keysyms of F1 and F24, and the range of the `XF86` keysyms.
const KEY_F1: u32 = 0xffbe;
const KEY_F24: u32 = 0xffd5;
const XF86_KEYS: std::ops::RangeInclusive<u32> = 0x1008_0000..=0x1008_ffff;

/// The keysyms of Print, Pause and Scroll_Lock (A5).
const KEYS_WITHOUT_TEXT: [u32; 3] = [0xff61, 0xff13, 0xff14];

/// The keysyms of the modifier and lock keys, as Skarn's `Keysym::is_modifier_key` has them:
/// Shift_L … Hyper_R (Caps_Lock and Shift_Lock among them), ISO_Lock … ISO_Level5_Lock (the
/// level and group keys), Mode_switch and Num_Lock.
const MODIFIER_KEYS: [std::ops::RangeInclusive<u32>; 3] = [0xffe1..=0xffee, 0xfe01..=0xfe13, 0xff7e..=0xff7f];

/// Every name xkb has for the keysyms of [`MODIFIER_KEYS`], in lower case.
const MODIFIER_NAMES: [&str; 42] = [
    "shift_l",
    "shift_r",
    "control_l",
    "control_r",
    "caps_lock",
    "shift_lock",
    "meta_l",
    "meta_r",
    "alt_l",
    "alt_r",
    "super_l",
    "super_r",
    "hyper_l",
    "hyper_r",
    "iso_lock",
    "iso_level2_latch",
    "iso_level3_shift",
    "iso_level3_latch",
    "iso_level3_lock",
    "iso_level5_shift",
    "iso_level5_latch",
    "iso_level5_lock",
    "iso_group_latch",
    "iso_group_lock",
    "iso_next_group",
    "iso_next_group_lock",
    "iso_prev_group",
    "iso_prev_group_lock",
    "iso_first_group",
    "iso_first_group_lock",
    "iso_last_group",
    "iso_last_group_lock",
    // Mode_switch and its aliases.
    "mode_switch",
    "iso_group_shift",
    "script_switch",
    "kana_switch",
    "arabic_switch",
    "greek_switch",
    "hebrew_switch",
    "hangul_switch",
    "sunaltgraph",
    "num_lock",
];

/// A trigger taken apart: the four modifiers Skarn tells apart and the name of the key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Trigger {
    pub logo: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    /// The keysym's name as written (Skarn resolves it case-insensitively).
    pub key: String,
}

impl Trigger {
    /// Takes `trigger` apart as Skarn's `parse_chord` does: `+`-separated modifiers, then the
    /// key (`Ctrl++` and a bare `+` name the `+` key). Fails, saying why, for an unknown
    /// modifier, a lock (`NUM`, `CAPS`), a missing key, or a key name that is no keysym name.
    pub fn parse(trigger: &str) -> Result<Trigger, String> {
        if trigger.len() > MAX_TRIGGER {
            return Err(format!("a trigger of {} bytes", trigger.len()));
        }
        let trimmed = trigger.trim();
        let (modifiers, key) = match trimmed.strip_suffix("++") {
            Some(prefix) => (prefix, "plus"),
            None if trimmed == "+" => ("", "plus"),
            None => match trimmed.rsplit_once('+') {
                Some((prefix, key)) => (prefix, key.trim()),
                None => ("", trimmed),
            },
        };
        if key.is_empty() {
            return Err("no key".into());
        }
        // Keysym names are letters, digits and underscores (`Scroll_Lock`, `XF86AudioMute`,
        // `U20AC`, `0xffbe`): anything else cannot name a key.
        if !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return Err(format!("{key:?} is not a keysym name"));
        }
        let mut parsed = Trigger {
            logo: false,
            ctrl: false,
            alt: false,
            shift: false,
            key: key.to_owned(),
        };
        for modifier in modifiers.split('+').map(str::trim).filter(|_| !modifiers.is_empty()) {
            match modifier.to_ascii_lowercase().as_str() {
                "super" | "logo" | "mod4" | "win" => parsed.logo = true,
                "ctrl" | "control" => parsed.ctrl = true,
                "alt" | "mod1" | "meta" => parsed.alt = true,
                "shift" => parsed.shift = true,
                "num" | "caps" => return Err(format!("{modifier:?} is a lock, which triggers ignore")),
                "" => return Err("an empty modifier".into()),
                other => return Err(format!("unknown modifier {other:?}")),
            }
        }
        Ok(parsed)
    }

    /// Whether an application may hold the trigger ([module documentation](self)).
    pub fn is_safe(&self) -> bool {
        !is_modifier(&self.key) && (self.logo || self.ctrl || self.alt || types_nothing(&self.key))
    }

    /// The trigger in Skarn's spelling: the modifiers in the order Super, Ctrl, Alt, Shift, then
    /// the key, a single letter in lower case (as Skarn's canonical form has it), any other name
    /// as written.
    pub fn spell(&self) -> String {
        let modifiers = [
            (self.logo, "Super"),
            (self.ctrl, "Ctrl"),
            (self.alt, "Alt"),
            (self.shift, "Shift"),
        ];
        let mut spelled: Vec<&str> = modifiers
            .into_iter()
            .filter_map(|(held, name)| held.then_some(name))
            .collect();
        let key = if self.key.len() == 1 {
            self.key.to_ascii_lowercase()
        } else {
            self.key.clone()
        };
        spelled.push(&key);
        spelled.join("+")
    }
}

/// Whether the key `name` types nothing: F1–F24 (also by their aliases `L1`–`L10`, `R1`–`R4`),
/// an `XF86` key, Print, Pause or Scroll_Lock, by name in any case, or as a `0x` keysym number.
fn types_nothing(name: &str) -> bool {
    if let Some(hex) = name.strip_prefix("0x").or_else(|| name.strip_prefix("0X")) {
        return u32::from_str_radix(hex, 16).is_ok_and(|keysym| {
            (KEY_F1..=KEY_F24).contains(&keysym) || XF86_KEYS.contains(&keysym) || KEYS_WITHOUT_TEXT.contains(&keysym)
        });
    }
    let lower = name.to_ascii_lowercase();
    let numbered = |prefix: &str, last: u32| {
        lower
            .strip_prefix(prefix)
            .filter(|digits| !digits.starts_with('0'))
            .and_then(|digits| digits.parse::<u32>().ok())
            .is_some_and(|n| (1..=last).contains(&n))
    };
    numbered("f", 24)
        || numbered("l", 10)
        || numbered("r", 4)
        || lower.starts_with("xf86")
        || matches!(lower.as_str(), "print" | "pause" | "scroll_lock")
}

/// Whether the key `name` is a modifier or lock key ([`MODIFIER_KEYS`]), by name in any case or
/// as a `0x` keysym number.
fn is_modifier(name: &str) -> bool {
    if let Some(hex) = name.strip_prefix("0x").or_else(|| name.strip_prefix("0X")) {
        return u32::from_str_radix(hex, 16)
            .is_ok_and(|keysym| MODIFIER_KEYS.iter().any(|keys| keys.contains(&keysym)));
    }
    MODIFIER_NAMES.contains(&name.to_ascii_lowercase().as_str())
}

/// Whether an application may hold `trigger`: it parses and [`Trigger::is_safe`] says so.
pub fn is_safe(trigger: &str) -> bool {
    Trigger::parse(trigger).is_ok_and(|trigger| trigger.is_safe())
}

/// The trigger an application suggests (`preferred_trigger`, XDG spelling) in Skarn's spelling,
/// for the dialog to start with; `None` when it cannot be used: it does not parse, names a lock,
/// or is not one an application may hold.
pub fn convert(preferred: &str) -> Option<String> {
    let trigger = match Trigger::parse(preferred) {
        Ok(trigger) => trigger,
        Err(why) => {
            tracing::debug!("ignoring the suggested trigger {preferred:?}: {why}");
            return None;
        }
    };
    if !trigger.is_safe() {
        tracing::debug!("ignoring the suggested trigger {preferred:?}: an application may not hold it");
        return None;
    }
    Some(trigger.spell())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xdg_triggers_are_spelled_as_skarn_does() {
        let cases = [
            ("CTRL+ALT+r", "Ctrl+Alt+r"),
            ("LOGO+SHIFT+p", "Super+Shift+p"),
            ("SHIFT+CTRL+LOGO+ALT+Return", "Super+Ctrl+Alt+Shift+Return"),
            ("CTRL+ALT+R", "Ctrl+Alt+r"),
            ("  Control + Mod1 + space ", "Ctrl+Alt+space"),
            ("Super+Shift+F9", "Super+Shift+F9"),
            ("win+meta+Escape", "Super+Alt+Escape"),
            ("CTRL++", "Ctrl+plus"),
            ("CTRL+ALT+XF86AudioMute", "Ctrl+Alt+XF86AudioMute"),
            ("F5", "F5"),
            ("SHIFT+F24", "Shift+F24"),
            ("XF86AudioPlay", "XF86AudioPlay"),
            ("print", "print"),
            ("Pause", "Pause"),
            ("Scroll_Lock", "Scroll_Lock"),
            ("SHIFT+0xffbe", "Shift+0xffbe"),
        ];
        for (xdg, skarn) in cases {
            assert_eq!(convert(xdg).as_deref(), Some(skarn), "{xdg}");
        }
    }

    #[test]
    fn unusable_suggestions_are_dropped() {
        for trigger in [
            "",
            "CTRL+",
            "CTRL+NUM+a",
            "NUM+F1",
            "CAPS+ALT+a",
            "HYPER+a",
            "CTRL++ALT+a",
            "CTRL+Page Up",
            "CTRL+a-b",
            "CTRL+\0",
        ] {
            assert_eq!(convert(trigger), None, "{trigger:?}");
        }
        let long = format!("CTRL+{}", "a".repeat(MAX_TRIGGER));
        assert_eq!(convert(&long), None);
    }

    /// Chord::is_safe, as Skarn has it, including A5.
    #[test]
    fn only_triggers_that_type_nothing_may_go_without_super_ctrl_or_alt() {
        for safe in [
            "Super+a",
            "Ctrl+a",
            "Alt+a",
            "Ctrl+Shift+a",
            "F1",
            "f12",
            "Shift+F24",
            "L1",
            "R4",
            "XF86AudioMute",
            "xf86_switch_vt_1",
            "Print",
            "Shift+Pause",
            "scroll_lock",
            "0x1008ff11",
            "0xFF61",
        ] {
            assert!(is_safe(safe), "{safe}");
        }
        for unsafe_ in [
            "a",
            "Shift+a",
            "Shift+A",
            "Return",
            "space",
            "F25",
            "F0",
            "F01",
            "L11",
            "R5",
            "KP_F1",
            "Menu",
            "Sys_Req",
            "Break",
            "3270_PrintScreen",
            "0x61",
            "0xffbd",
            "U20AC",
            "NUM+F1",
            "",
        ] {
            assert!(!is_safe(unsafe_), "{unsafe_}");
        }
        // A modifier or lock key is never the key, whatever the modifiers: by any of its names,
        // in any case, or by its number.
        for modifier in [
            "CTRL+Control_L",
            "Ctrl+control_r",
            "ALT+Alt_L",
            "ALT+Alt_R",
            "LOGO+Super_L",
            "Super+SUPER_R",
            "ALT+SHIFT+Shift_L",
            "Ctrl+Shift_R",
            "Ctrl+Meta_L",
            "Alt+Meta_R",
            "Super+Hyper_L",
            "Super+Hyper_R",
            "CTRL+Caps_Lock",
            "Ctrl+Shift_Lock",
            "Ctrl+Num_Lock",
            "Ctrl+Mode_switch",
            "Ctrl+script_switch",
            "Ctrl+ISO_Group_Shift",
            "Ctrl+Greek_switch",
            "Ctrl+SunAltGraph",
            "CTRL+ISO_Level3_Shift",
            "Ctrl+iso_level2_latch",
            "Ctrl+ISO_Level5_Lock",
            "Ctrl+ISO_Lock",
            "ALT+ISO_Next_Group",
            "Alt+ISO_First_Group_Lock",
            "Alt+ISO_Last_Group_Lock",
            "Ctrl+0xffe3",
            "Ctrl+0xFFE1",
            "Ctrl+0xffee",
            "Ctrl+0xfe03",
            "Ctrl+0xfe13",
            "Ctrl+0xff7e",
            "Ctrl+0xff7f",
            "Super+Ctrl+Alt+Shift+Control_L",
        ] {
            assert!(!is_safe(modifier), "{modifier}");
            assert_eq!(convert(modifier), None, "{modifier}");
        }
        // Their neighbours are keys like any other.
        for key in [
            "Ctrl+0xffe0",
            "Ctrl+0xffef",
            "Ctrl+0xfe00",
            "Ctrl+0xfe14",
            "Ctrl+0xff7d",
            "Ctrl+0xff80",
        ] {
            assert!(is_safe(key), "{key}");
        }
    }

    #[test]
    fn a_trigger_comes_apart() {
        assert_eq!(
            Trigger::parse("LOGO+SHIFT+p").unwrap(),
            Trigger {
                logo: true,
                ctrl: false,
                alt: false,
                shift: true,
                key: "p".into(),
            }
        );
        assert_eq!(Trigger::parse("+").unwrap().key, "plus");
        assert!(Trigger::parse("CTRL+NUM+a").unwrap_err().contains("lock"));
        assert!(Trigger::parse("FOO+a").unwrap_err().contains("unknown modifier"));
    }
}
