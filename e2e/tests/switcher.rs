//! The Alt+Tab window switcher end to end (`docs/SWITCHER.md`, `docs/design/switcher.md`): keys
//! through the test socket, the focus read back from the IPC, the card read back from the screen.
//!
//! Scenarios are written with `skarn_e2e::scenario!` and begin with `gate()?` (contract A32). A
//! chord tapped through the test socket goes down and up at once, which is a quick tap; to hold Alt
//! the scenarios press its key by code and let it go later.

use std::{thread::sleep, time::Duration};

use serde_json::json;
use skarn_e2e::testctl::Press;
use skarn_e2e::*;

const OUT: &str = "HEADLESS-1";

/// Linux input codes of the keys held and pressed.
const KEY_ESC: u32 = 1;
const KEY_TAB: u32 = 15;
const KEY_ENTER: u32 = 28;
const KEY_LEFTALT: u32 = 56;

/// A little longer than `[switcher] delay_ms` (150 ms).
const PAST_THE_DELAY: Duration = Duration::from_millis(400);

/// Three windows, opened in this order: the last has the focus, and the history, newest first, is
/// `c`, `b`, `a`. Each one is waited for before the next starts, because clients started together
/// map in no fixed order.
fn three_windows(s: &Session) -> [Client; 3] {
    let mut open = |app: &str, rgb: [u8; 3]| {
        let client = s.solid_window(app, rgb);
        s.wait_window(|w| w.app_id == app && w.visible && w.focused);
        client
    };
    [open("a", [255, 0, 0]), open("b", [0, 255, 0]), open("c", [0, 0, 255])]
}

/// Waits for `app` to have the keyboard focus.
fn focused(s: &Session, app: &str) {
    s.wait_window(|w| w.app_id == app && w.focused);
}

/// What the output shows, with the pointer parked out of the way and the frames settled.
fn screen(s: &Session) -> Image {
    s.park_pointer();
    s.wait_idle();
    s.readback(OUT, None)
}

/// A patch of the output's bottom-right corner, where the windows (placed from the top-left) never
/// are: the desktop, which the scrim of a card dims.
fn corner(image: &Image) -> Image {
    image.crop(image.width - 80, image.height - 80, 40, 40)
}

/// Whether the desktop in `after` is not the desktop in `before`: something dims it.
fn dimmed(before: &Image, after: &Image) -> bool {
    !corner(after).differences(&corner(before), 1, |_, _| false).is_empty()
}

scenario! {
    /// ALT-1: Alt+Tab tapped quickly switches to the window used before the focused one, and again
    /// back, and the switcher leaves nothing on the screen: the output shows what it showed.
    fn alt1_a_quick_tap_flips_between_the_last_two_windows() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().start()?;
        let _windows = three_windows(&s);
        let before = screen(&s);

        s.ctl().tap("Alt+Tab");
        focused(&s, "b");
        s.ctl().tap("Alt+Tab");
        focused(&s, "c");
        s.ctl().tap("Alt+Tab");
        focused(&s, "b");

        let after = screen(&s);
        // Nothing of the switcher is left on the screen, and none was ever drawn that the frames
        // above could have caught: the desktop is as it was.
        assert!(!dimmed(&before, &after), "the switcher left a scrim: {}", after.describe());
        Ok(())
    }
}

scenario! {
    /// ALT-2: Alt held, Tab pressed: after the delay the card dims the output; Tab again moves the
    /// selection; letting go of Alt focuses the selected window and the card goes.
    fn alt2_holding_alt_shows_the_card_and_releasing_it_focuses() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().start()?;
        let _windows = three_windows(&s);
        let before = screen(&s);

        s.ctl().key(KEY_LEFTALT, Press::Pressed);
        s.ctl().key(KEY_TAB, Press::Tap);
        // Within the delay nothing is drawn: this is what a tap does.
        let early = screen(&s);
        assert!(!dimmed(&before, &early), "the card was drawn before its delay: {}", early.describe());
        sleep(PAST_THE_DELAY);
        let shown = screen(&s);
        assert!(dimmed(&before, &shown), "no card and scrim after the delay: {}", shown.describe());
        // The windows have not been focused yet.
        focused(&s, "c");

        // The selection goes on to `a`; Alt up focuses it.
        s.ctl().key(KEY_TAB, Press::Tap);
        s.ctl().key(KEY_LEFTALT, Press::Released);
        focused(&s, "a");
        let gone = screen(&s);
        assert!(!dimmed(&before, &gone), "the card is still there: {}", gone.describe());
        Ok(())
    }
}

scenario! {
    /// ALT-3: Esc closes the card and leaves the focus where it was; letting go of Alt afterwards
    /// changes nothing.
    fn alt3_escape_cancels() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().start()?;
        let _windows = three_windows(&s);
        let before = screen(&s);

        s.ctl().key(KEY_LEFTALT, Press::Pressed);
        s.ctl().key(KEY_TAB, Press::Tap);
        sleep(PAST_THE_DELAY);
        assert!(dimmed(&before, &screen(&s)), "the card is not up");
        s.ctl().key(KEY_ESC, Press::Tap);
        let closed = screen(&s);
        assert!(!dimmed(&before, &closed), "the card is still there: {}", closed.describe());
        s.ctl().key(KEY_LEFTALT, Press::Released);
        focused(&s, "c");
        Ok(())
    }
}

scenario! {
    /// ALT-4: the IPC's `switch-window` opens the switcher with no modifier to wait for: the card is
    /// up at once and stays until Enter, which focuses the selection; `backward` moves it back.
    fn alt4_the_ipc_action_opens_it_and_enter_confirms() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().start()?;
        let _windows = three_windows(&s);
        let before = screen(&s);

        s.ipc().action(json!({ "switch-window": "forward" })).expect("switch-window failed");
        let shown = screen(&s);
        assert!(dimmed(&before, &shown), "no card: {}", shown.describe());
        sleep(PAST_THE_DELAY);
        assert!(dimmed(&before, &screen(&s)), "the card went by itself");
        // Back from `b` to `c`, the window that has the focus; Enter confirms it.
        s.ipc().action(json!({ "switch-window": "backward" })).expect("switch-window backward failed");
        s.ctl().key(KEY_ENTER, Press::Tap);
        focused(&s, "c");
        let gone = screen(&s);
        assert!(!dimmed(&before, &gone), "the card is still there: {}", gone.describe());

        // And forward, Enter: the window used before.
        s.ipc().action(json!({ "switch-window": "forward" })).expect("switch-window failed");
        s.ctl().key(KEY_ENTER, Press::Tap);
        focused(&s, "b");
        Ok(())
    }
}

scenario! {
    /// ALT-5: `[switcher]` chooses the chords and the delay; with the delay 0 the card is up at the
    /// first Tab, and the config's own `[binds]` entry on Alt+Tab keeps the chord.
    fn alt5_the_config_chooses_the_chords_and_the_users_binds_win() -> Result<(), Skip> {
        gate()?;
        let config = "[switcher]\nforward = \"Ctrl+grave\"\nbackward = \"Ctrl+Shift+grave\"\ndelay_ms = 0\n";
        let s = SessionBuilder::new().config(config).bind("Alt+Tab", "\"toggle-maximize\"").start()?;
        let _windows = three_windows(&s);

        // Alt+Tab is the user's: it maximizes the focused window, which a card opening on the
        // chord would have left alone (the maximized window covers the corner `dimmed` reads).
        s.ctl().tap("Alt+Tab");
        s.wait_window(|w| w.app_id == "c" && w.maximized);
        s.ctl().tap("Alt+Tab");
        s.wait_window(|w| w.app_id == "c" && !w.maximized);

        // Ctrl+grave tapped: a quick tap all the same.
        s.ctl().tap("Ctrl+grave");
        focused(&s, "b");
        Ok(())
    }
}
