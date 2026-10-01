//! A fullscreen window and the focus end to end (`docs/design/fullscreen-focus.md`): it covers its
//! output only while it has the focus; a window that takes the focus is drawn over it, with the
//! bar, and the fullscreen window stays fullscreen. `[general] fullscreen_unfocus` picks lowering
//! (the default), minimizing or keeping.
//!
//! Scenarios begin with `gate()?` (contract A32) and run on a headless Skarn with the panel on
//! (the bar is what hides and shows). Alt+Tab is tapped through the test socket: a quick tap
//! flips between the last two windows.

use serde_json::json;
use skarn_e2e::*;

const OUT: &str = "HEADLESS-1";

/// A rectangle inside the client area of `window`, away from the titlebar and the border.
fn inside(window: &skarn_ipc::model::Window) -> LogicalRect {
    LogicalRect::new(window.geometry.x + 20, window.geometry.y + 20, 40, 40)
}

/// A patch of the screen readback in `rect`, with the pointer parked and the frames settled.
fn patch(s: &Session, rect: LogicalRect) -> Image {
    s.park_pointer();
    s.wait_idle();
    s.readback(OUT, Some(rect))
}

fn bar_shown(s: &Session) -> bool {
    s.panel_layout(OUT).bar.is_some()
}

/// A fullscreen red window `full`, then a green one `other` that takes the focus. Returns both
/// as the IPC lists them once `other` has the focus.
fn full_then_other(s: &Session) -> (Client, Client, skarn_ipc::model::Window) {
    let full = s.solid_window_with("full", [255, 0, 0], &["--fullscreen"]);
    s.wait_window(|w| w.app_id == "full" && w.fullscreen && w.visible && w.focused);
    wait_until("the bar to hide", PATIENCE, || {
        (!bar_shown(s)).then_some(())
    });
    let other = s.solid_window_with("other", [0, 255, 0], &["--size", "400x300"]);
    let window = s.wait_window(|w| w.app_id == "other" && w.visible && w.focused);
    (full, other, window)
}

scenario! {
    /// FF-1: Alt+Tab to a window while another is fullscreen puts the fullscreen window behind it:
    /// the chosen window and the bar are visible, the fullscreen window is still fullscreen; Alt+Tab
    /// back covers the output again (bar hidden, all one colour); and once more.
    fn ff1_alt_tab_lowers_and_raises_a_fullscreen_window() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().panel().start()?;
        let (_full, _other, other) = full_then_other(&s);

        // The window that opened is over the fullscreen one, and the bar is back.
        wait_until("the bar to show", PATIENCE, || bar_shown(&s).then_some(()));
        let seen = patch(&s, inside(&other));
        assert!(seen.all_near(Rgb(0, 255, 0), 1), "the new window is in front: {}", seen.describe());
        assert!(s.wait_window(|w| w.app_id == "full" && w.fullscreen && w.visible).fullscreen);

        // Back to the fullscreen window: it covers.
        s.ctl().tap("Alt+Tab");
        s.wait_window(|w| w.app_id == "full" && w.focused);
        wait_until("the bar to hide", PATIENCE, || (!bar_shown(&s)).then_some(()));
        let covered = patch(&s, inside(&other));
        assert!(covered.all_near(Rgb(255, 0, 0), 1), "the fullscreen window covers: {}", covered.describe());

        // And away again.
        s.ctl().tap("Alt+Tab");
        s.wait_window(|w| w.app_id == "other" && w.focused);
        wait_until("the bar to show", PATIENCE, || bar_shown(&s).then_some(()));
        let seen = patch(&s, inside(&other));
        assert!(seen.all_near(Rgb(0, 255, 0), 1), "{}", seen.describe());
        Ok(())
    }
}

scenario! {
    /// FF-2: with `fullscreen_unfocus = "minimize"` the fullscreen window is minimized when another
    /// window takes the focus, and Alt+Tab to it restores it fullscreen, covering the output.
    fn ff2_minimize_hides_the_fullscreen_window_until_it_is_focused() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new()
            .panel()
            .config("[general]\nfullscreen_unfocus = \"minimize\"\n")
            .start()?;
        let (_full, _other, other) = full_then_other(&s);
        s.wait_window(|w| w.app_id == "full" && w.minimized);
        wait_until("the bar to show", PATIENCE, || bar_shown(&s).then_some(()));

        s.ctl().tap("Alt+Tab");
        s.wait_window(|w| w.app_id == "full" && w.focused && w.fullscreen && !w.minimized);
        wait_until("the bar to hide", PATIENCE, || (!bar_shown(&s)).then_some(()));
        let covered = patch(&s, inside(&other));
        assert!(covered.all_near(Rgb(255, 0, 0), 1), "{}", covered.describe());
        Ok(())
    }
}

scenario! {
    /// FF-3: with `fullscreen_unfocus = "keep"` a window that takes the focus stays hidden behind
    /// the fullscreen one, as before.
    fn ff3_keep_covers_whatever_has_the_focus() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new()
            .panel()
            .config("[general]\nfullscreen_unfocus = \"keep\"\n")
            .start()?;
        let (_full, _other, other) = full_then_other(&s);
        let covered = patch(&s, inside(&other));
        assert!(covered.all_near(Rgb(255, 0, 0), 1), "{}", covered.describe());
        assert!(!bar_shown(&s));
        Ok(())
    }
}

scenario! {
    /// FF-4: a window taking the focus on the other output leaves the fullscreen window covering its
    /// own output.
    fn ff4_the_other_output_does_not_uncover() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().output("HEADLESS-2", 1920, 1080, 60).start()?;
        let _full = s.solid_window_with("full", [255, 0, 0], &["--fullscreen"]);
        s.wait_window(|w| w.app_id == "full" && w.fullscreen && w.visible && w.focused);
        s.ipc().action(json!({ "focus-output": { "output": "HEADLESS-2" } })).expect("focus-output");
        let _other = s.solid_window_with("other", [0, 255, 0], &["--size", "400x300"]);
        let other = s.wait_window(|w| w.app_id == "other" && w.visible && w.focused);
        assert_eq!(other.output.as_ref().map(|o| o.as_str()), Some("HEADLESS-2"));
        let covered = patch(&s, LogicalRect::new(100, 100, 40, 40));
        assert!(covered.all_near(Rgb(255, 0, 0), 1), "{}", covered.describe());
        Ok(())
    }
}
