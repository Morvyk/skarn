//! Which keys type a keysym in a keymap, for input that names keys rather than key codes: the
//! IPC's `key` action (`"ctrl+shift+t"`, `"Super+1"`, `"Return"`; 02 §13.5) and the test control
//! socket's key verbs, which both go through the seat as a keyboard would.
//!
//! The lookup reads the keymap the way the seat does: for each set of level modifiers (none,
//! Shift, the third-level shift that AltGr is on most European layouts, both) it presses those
//! modifier keys in a fresh xkb state with the layout locked, and asks every key what it types
//! then. The first key that types the keysym with the fewest modifiers wins, so `e` is the `e` key
//! alone, `E` that key with Shift and `@` on a Swedish layout AltGr+2. Pressing the modifiers as
//! keys, in the order Shift, Ctrl, Alt, Super, third-level shift, is also how the stroke is sent:
//! each modifier is the first key whose level-0 keysym is `Shift_L`, `Control_L`, `Alt_L`,
//! `Super_L` or `ISO_Level3_Shift`.
//!
//! Characters the layout does not have (`é` on a US layout, Cyrillic, emoji) are not found: the
//! typist (S1.IPC.11) types those with a keymap of its own.

use smithay::input::keyboard::{
    keysyms,
    xkb::{self, KeyDirection},
    Keycode, Keysym,
};

use crate::{config::Chord, state::Skarn};

/// The keys that type something: `keycode` with the modifier keys `mods` held, in the order
/// they go down (and come up in reverse).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyStroke {
    /// The key (an xkb keycode: evdev code + 8).
    pub keycode: Keycode,
    /// The modifier keys, in the order Shift, Ctrl, Alt, Super, third-level shift.
    pub mods: Vec<Keycode>,
}

/// Why a chord or keysym has no key in the keymap.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Unmapped {
    /// No key types the keysym, at any level the lookup tries.
    #[error("no key of the keyboard layout types {}", xkb::keysym_get_name(*.0))]
    Key(Keysym),
    /// The keymap has no key for a modifier the chord needs.
    #[error("the keyboard layout has no {} key", xkb::keysym_get_name(*.0))]
    Modifier(Keysym),
}

/// The level modifiers a keysym needs on its key.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Level {
    shift: bool,
    level3: bool,
}

/// The sets of level modifiers tried, fewest first.
const LEVELS: [Level; 4] = [
    Level {
        shift: false,
        level3: false,
    },
    Level {
        shift: true,
        level3: false,
    },
    Level {
        shift: false,
        level3: true,
    },
    Level {
        shift: true,
        level3: true,
    },
];

/// The keycodes of `keymap`, lowest first.
fn keycodes(keymap: &xkb::Keymap) -> impl Iterator<Item = Keycode> {
    (keymap.min_keycode().raw()..=keymap.max_keycode().raw()).map(Keycode::new)
}

/// The first key whose level-0 keysym in `layout` is `modifier` (`Shift_L`, …).
fn modifier_key(keymap: &xkb::Keymap, layout: u32, modifier: Keysym) -> Option<Keycode> {
    keycodes(keymap).find(|&key| keymap.key_get_syms_by_level(key, layout, 0).contains(&modifier))
}

/// The modifier key for `modifier`, or why there is none.
fn required_modifier(keymap: &xkb::Keymap, layout: u32, modifier: Keysym) -> Result<Keycode, Unmapped> {
    modifier_key(keymap, layout, modifier).ok_or(Unmapped::Modifier(modifier))
}

/// The highest keycode X11 has: XWayland's clients never see a key above it.
const MAX_X11_KEYCODE: u32 = 255;

/// The key that types `keysym` in `layout` with the fewest level modifiers, and those modifiers.
///
/// Keys X11 clients can see come first, at any level: xkeyboard-config gives some keysyms a
/// dedicated key above keycode 255 as well (`EuroSign` is `KEY_EURO`, 443, on every layout), and
/// a key XWayland drops would type nothing in an X11 window. Such a key is used only when the
/// layout has the keysym nowhere else.
fn find_key(keymap: &xkb::Keymap, layout: u32, keysym: Keysym) -> Option<(Keycode, Level)> {
    let shift = modifier_key(keymap, layout, Keysym::new(keysyms::KEY_Shift_L));
    let level3 = modifier_key(keymap, layout, Keysym::new(keysyms::KEY_ISO_Level3_Shift));
    let mut states = Vec::new();
    for level in LEVELS {
        let held: Option<Vec<Keycode>> = [(level.shift, shift), (level.level3, level3)]
            .into_iter()
            .filter(|(wanted, _)| *wanted)
            // `None` when the layout has no key for a modifier: it cannot reach this level.
            .map(|(_, key)| key)
            .collect();
        let Some(held) = held else {
            continue;
        };
        let mut state = xkb::State::new(keymap);
        state.update_mask(0, 0, 0, 0, 0, layout);
        for &key in &held {
            state.update_key(key, KeyDirection::Down);
        }
        states.push((level, held, state));
    }
    for x11 in [true, false] {
        for (level, held, state) in &states {
            let found = keycodes(keymap)
                .filter(|key| (key.raw() <= MAX_X11_KEYCODE) == x11 && !held.contains(key))
                .find(|&key| state.key_get_syms(key).contains(&keysym));
            if let Some(key) = found {
                return Some((key, *level));
            }
        }
    }
    None
}

/// The key that types `keysym` in the layout `layout` of `keymap`: at level 0 with no modifier
/// if some key has it there, else with the modifiers of the level it is on (Shift, the
/// third-level shift, or both). `None` when no key types it.
#[allow(dead_code)] // Called by the test control socket's key verbs (S1.TEST.4).
pub fn keycode_for(keymap: &xkb::Keymap, layout: u32, keysym: Keysym) -> Option<KeyStroke> {
    let (keycode, level) = find_key(keymap, layout, keysym)?;
    let mut mods = Vec::new();
    if level.shift {
        mods.extend(modifier_key(keymap, layout, Keysym::new(keysyms::KEY_Shift_L)));
    }
    if level.level3 {
        mods.extend(modifier_key(keymap, layout, Keysym::new(keysyms::KEY_ISO_Level3_Shift)));
    }
    Some(KeyStroke { keycode, mods })
}

/// The keys of `chord` (the config's chord syntax, [`crate::config::parse_chord`]) in the
/// layout `layout` of `keymap`: its key as [`keycode_for`] finds it, with the chord's modifiers
/// and those the key's level needs, each once, in the order Shift, Ctrl, Alt, Super, third-level
/// shift. A chord's key is kept lower-case, so `Shift+E` is the `e` key with Shift.
#[allow(dead_code)] // Called by the IPC's `key` action (S1.IPC.9).
pub fn resolve_chord(keymap: &xkb::Keymap, layout: u32, chord: &Chord) -> Result<KeyStroke, Unmapped> {
    let (keycode, level) = find_key(keymap, layout, chord.keysym).ok_or(Unmapped::Key(chord.keysym))?;
    let wanted = [
        (chord.shift || level.shift, keysyms::KEY_Shift_L),
        (chord.ctrl, keysyms::KEY_Control_L),
        (chord.alt, keysyms::KEY_Alt_L),
        (chord.logo, keysyms::KEY_Super_L),
        (level.level3, keysyms::KEY_ISO_Level3_Shift),
    ];
    let mods = wanted
        .into_iter()
        .filter(|(held, _)| *held)
        .map(|(_, modifier)| required_modifier(keymap, layout, Keysym::new(modifier)))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(KeyStroke { keycode, mods })
}

impl Skarn {
    /// Runs `lookup` with the seat keyboard's keymap and its active layout, as the lookups above
    /// take them. `lookup` must not keep a clone of the keymap (a new reference to it): Smithay
    /// lends it only for the call (`Xkb::keymap`'s safety rule). `None` without a keyboard.
    #[allow(dead_code)] // Used by the IPC's `key` action (S1.IPC.9) and the test socket (S1.TEST.4).
    pub(crate) fn with_seat_keymap<T>(&mut self, lookup: impl FnOnce(&xkb::Keymap, u32) -> T) -> Option<T> {
        let keyboard = self.seat.get_keyboard()?;
        let mut lookup = Some(lookup);
        keyboard.with_xkb_state(self, |context| {
            let xkb = context.xkb().lock().unwrap();
            let layout = xkb.active_layout().0;
            // SAFETY: the keymap is used only inside this closure, and `lookup` keeps no
            // reference to it (see above).
            let keymap = unsafe { xkb.keymap() };
            lookup.take().map(|lookup| lookup(keymap, layout))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::config::parse_chord;

    /// Key codes (evdev + 8) of the keys the tests expect.
    const KEY_1: u32 = 10;
    const KEY_2: u32 = 11;
    const KEY_5: u32 = 14;
    const KEY_Q: u32 = 24;
    const KEY_E: u32 = 26;
    const KEY_T: u32 = 28;
    const KEY_SHIFT_L: u32 = 50;
    const KEY_CTRL_L: u32 = 37;
    const KEY_ALT_L: u32 = 64;
    const KEY_SUPER_L: u32 = 133;
    const KEY_RETURN: u32 = 36;
    /// `KEY_EURO`, the dedicated Euro key xkeyboard-config gives every layout.
    const KEY_EURO: u32 = 443;

    /// The keymap of `layout` (`"us"`, `"se"`, `"us,se"`, …) with the evdev rules and the
    /// default model and options, as xkeyboard-config has it.
    fn keymap(layout: &str) -> xkb::Keymap {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        xkb::Keymap::new_from_names(
            &context,
            "evdev",
            "pc105",
            layout,
            "",
            None,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .unwrap_or_else(|| panic!("xkeyboard-config compiles the {layout} layout"))
    }

    fn sym(name: &str) -> Keysym {
        let sym = xkb::keysym_from_name(name, xkb::KEYSYM_NO_FLAGS);
        assert_ne!(sym, Keysym::NoSymbol, "{name} is a keysym");
        sym
    }

    fn codes(stroke: &KeyStroke) -> (u32, Vec<u32>) {
        (stroke.keycode.raw(), stroke.mods.iter().map(|key| key.raw()).collect())
    }

    /// The level-0 keysym of `key` in the keymap, to check a modifier key is the one it should be.
    fn level0(keymap: &xkb::Keymap, layout: u32, key: Keycode) -> Keysym {
        keymap.key_get_syms_by_level(key, layout, 0)[0]
    }

    fn resolve(keymap: &xkb::Keymap, layout: u32, chord: &str) -> Result<KeyStroke, Unmapped> {
        resolve_chord(keymap, layout, &parse_chord(chord).unwrap())
    }

    #[test]
    fn a_level_0_keysym_needs_no_modifier() {
        let us = keymap("us");
        let stroke = keycode_for(&us, 0, sym("e")).unwrap();
        assert_eq!(codes(&stroke), (KEY_E, vec![]));
        let stroke = keycode_for(&us, 0, sym("Return")).unwrap();
        assert_eq!(codes(&stroke), (KEY_RETURN, vec![]));
    }

    #[test]
    fn a_shifted_keysym_maps_to_its_key_with_shift_in_us_and_se() {
        let us = keymap("us");
        // `E`, `!` and `@` are Shift levels of e, 1 and 2 on a US keyboard.
        assert_eq!(
            codes(&keycode_for(&us, 0, sym("E")).unwrap()),
            (KEY_E, vec![KEY_SHIFT_L])
        );
        assert_eq!(
            codes(&keycode_for(&us, 0, sym("exclam")).unwrap()),
            (KEY_1, vec![KEY_SHIFT_L])
        );
        assert_eq!(
            codes(&keycode_for(&us, 0, sym("at")).unwrap()),
            (KEY_2, vec![KEY_SHIFT_L])
        );

        let se = keymap("se");
        // On a Swedish keyboard Shift+2 is `"`, and `@` is AltGr+2.
        assert_eq!(
            codes(&keycode_for(&se, 0, sym("quotedbl")).unwrap()),
            (KEY_2, vec![KEY_SHIFT_L])
        );
        assert_eq!(
            codes(&keycode_for(&se, 0, sym("E")).unwrap()),
            (KEY_E, vec![KEY_SHIFT_L])
        );
        let at = keycode_for(&se, 0, sym("at")).unwrap();
        assert_eq!(at.keycode.raw(), KEY_2);
        assert_eq!(at.mods.len(), 1);
        assert_eq!(level0(&se, 0, at.mods[0]), sym("ISO_Level3_Shift"));
    }

    #[test]
    fn third_level_keysyms_use_altgr_in_se_and_de() {
        let se = keymap("se");
        // Swedish keyboards have `€` on AltGr+5 (and AltGr+e): the lower key wins.
        let euro = keycode_for(&se, 0, sym("EuroSign")).unwrap();
        assert_eq!(euro.keycode.raw(), KEY_5);
        assert_eq!(euro.mods.len(), 1);
        assert_eq!(level0(&se, 0, euro.mods[0]), sym("ISO_Level3_Shift"));

        let de = keymap("de");
        let at = keycode_for(&de, 0, sym("at")).unwrap();
        assert_eq!(at.keycode.raw(), KEY_Q);
        assert_eq!(at.mods.len(), 1);
        assert_eq!(level0(&de, 0, at.mods[0]), sym("ISO_Level3_Shift"));
        let euro = keycode_for(&de, 0, sym("EuroSign")).unwrap();
        assert_eq!(euro.keycode.raw(), KEY_E);

        // A US keyboard has no third level: `€` is only on the dedicated Euro key, which X11
        // clients cannot see, so it comes last.
        let us = keymap("us");
        assert_eq!(
            codes(&keycode_for(&us, 0, sym("EuroSign")).unwrap()),
            (KEY_EURO, vec![])
        );
    }

    #[test]
    fn a_chord_presses_its_modifiers_in_order() {
        let us = keymap("us");
        let stroke = resolve(&us, 0, "ctrl+shift+t").unwrap();
        assert_eq!(codes(&stroke), (KEY_T, vec![KEY_SHIFT_L, KEY_CTRL_L]));
        let stroke = resolve(&us, 0, "Super+Alt+Ctrl+Shift+e").unwrap();
        assert_eq!(
            codes(&stroke),
            (KEY_E, vec![KEY_SHIFT_L, KEY_CTRL_L, KEY_ALT_L, KEY_SUPER_L])
        );
        // `Super+Shift+E` is the e key: chords keep their key lower-case.
        let stroke = resolve(&us, 0, "Super+Shift+E").unwrap();
        assert_eq!(codes(&stroke), (KEY_E, vec![KEY_SHIFT_L, KEY_SUPER_L]));
        assert_eq!(codes(&resolve(&us, 0, "Return").unwrap()), (KEY_RETURN, vec![]));
        let volume = resolve(&us, 0, "XF86AudioRaiseVolume").unwrap();
        assert!(volume.mods.is_empty());
        assert_eq!(level0(&us, 0, volume.keycode), sym("XF86AudioRaiseVolume"));
    }

    #[test]
    fn a_chord_adds_the_modifiers_its_key_level_needs_once() {
        let us = keymap("us");
        // `!` needs Shift, which the chord names too: pressed once.
        assert_eq!(codes(&resolve(&us, 0, "exclam").unwrap()), (KEY_1, vec![KEY_SHIFT_L]));
        assert_eq!(
            codes(&resolve(&us, 0, "Shift+exclam").unwrap()),
            (KEY_1, vec![KEY_SHIFT_L])
        );
        assert_eq!(
            codes(&resolve(&us, 0, "Ctrl+at").unwrap()),
            (KEY_2, vec![KEY_SHIFT_L, KEY_CTRL_L])
        );

        let se = keymap("se");
        let stroke = resolve(&se, 0, "Ctrl+at").unwrap();
        assert_eq!(stroke.keycode.raw(), KEY_2);
        assert_eq!(stroke.mods.len(), 2);
        assert_eq!(stroke.mods[0].raw(), KEY_CTRL_L);
        assert_eq!(level0(&se, 0, stroke.mods[1]), sym("ISO_Level3_Shift"));

        let de = keymap("de");
        let stroke = resolve(&de, 0, "EuroSign").unwrap();
        assert_eq!(stroke.keycode.raw(), KEY_E);
        assert_eq!(level0(&de, 0, stroke.mods[0]), sym("ISO_Level3_Shift"));
    }

    #[test]
    fn a_key_the_layout_lacks_is_unmapped() {
        let us = keymap("us");
        // Neither Cyrillic nor accented letters are on a US keyboard, whatever the modifiers.
        assert_eq!(resolve(&us, 0, "Cyrillic_a"), Err(Unmapped::Key(sym("Cyrillic_a"))));
        assert_eq!(keycode_for(&us, 0, sym("eacute")), None);
        assert_eq!(
            Unmapped::Key(sym("Cyrillic_a")).to_string(),
            "no key of the keyboard layout types Cyrillic_a"
        );
        assert_eq!(
            Unmapped::Modifier(sym("Super_L")).to_string(),
            "the keyboard layout has no Super_L key"
        );
    }

    #[test]
    fn the_layout_index_picks_the_group() {
        let both = keymap("us,se");
        // Group 0 is US, group 1 Swedish: Shift+2 is `@` in one and `"` in the other.
        assert_eq!(
            codes(&keycode_for(&both, 0, sym("at")).unwrap()),
            (KEY_2, vec![KEY_SHIFT_L])
        );
        assert_eq!(
            codes(&keycode_for(&both, 1, sym("quotedbl")).unwrap()),
            (KEY_2, vec![KEY_SHIFT_L])
        );
        let at = keycode_for(&both, 1, sym("at")).unwrap();
        assert_eq!(at.keycode.raw(), KEY_2);
        assert_eq!(level0(&both, 1, at.mods[0]), sym("ISO_Level3_Shift"));
        // Swedish letters are only in group 1.
        assert!(keycode_for(&both, 1, sym("aring")).is_some());
        assert_eq!(keycode_for(&both, 0, sym("aring")), None);
    }
}
