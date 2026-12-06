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
        assert_eq!(other.output.as_deref(), Some("HEADLESS-2"));
        let covered = patch(&s, LogicalRect::new(100, 100, 40, 40));
        assert!(covered.all_near(Rgb(255, 0, 0), 1), "{}", covered.describe());
        Ok(())
    }
}

scenario! {
    /// FF-5: a maximized window that goes fullscreen has the whole output, and keeps it: behind
    /// the bar and the window that takes the focus, and when it covers again. (The bar, flush
    /// with the edge for a maximized window, floats again once that window is fullscreen, which
    /// changes what the bar takes from the windows; the maximized windows are then fitted to
    /// what is left, and the fullscreen one, maximized still, was fitted with them: it stood
    /// beside the bar rather than behind it.)
    fn ff5_a_maximized_window_gone_fullscreen_keeps_the_whole_output() -> Result<(), Skip> {
        gate()?;
        // The panel's own bar: floating, and flush while a window is maximized.
        let s = SessionBuilder::new().panel().floating_bar().start()?;
        let whole = (0, 0, 2560, 1440);
        let place = |s: &Session| {
            let window = s.wait_window(|w| w.app_id == "full");
            (window.geometry.x, window.geometry.y, window.geometry.width, window.geometry.height)
        };
        let _full = s.solid_window_with("full", [255, 0, 0], &["--size", "600x400"]);
        let window = s.wait_window(|w| w.app_id == "full" && w.visible && w.focused);
        let id = window.id.clone();
        s.ipc()
            .action(json!({ "maximize-window": { "state": "on", "id": id } }))
            .expect("maximize-window");
        s.wait_window(|w| w.app_id == "full" && w.maximized);
        s.wait_idle();
        assert_ne!(place(&s), whole, "maximized, the window leaves the bar its strip");
        s.ipc()
            .action(json!({ "fullscreen-window": { "state": "on", "id": id } }))
            .expect("fullscreen-window");
        s.wait_window(|w| w.app_id == "full" && w.fullscreen);
        wait_until("the bar to hide", PATIENCE, || (!bar_shown(&s)).then_some(()));
        // Until the bar's strip is what it will stay, and the windows are fitted to it.
        s.wait_idle();
        std::thread::sleep(std::time::Duration::from_millis(500));
        s.wait_idle();
        assert_eq!(place(&s), whole, "fullscreen");

        // Another window takes the focus: the bar is back, over the fullscreen window, which is
        // as large as the output behind both.
        let _other = s.solid_window_with("other", [0, 255, 0], &["--size", "400x300"]);
        s.wait_window(|w| w.app_id == "other" && w.visible && w.focused);
        wait_until("the bar to show", PATIENCE, || bar_shown(&s).then_some(()));
        s.wait_idle();
        std::thread::sleep(std::time::Duration::from_millis(500));
        s.wait_idle();
        assert_eq!(place(&s), whole, "behind the bar");
        // In the corners at the bar's edge, beside a floating bar and outside the other window,
        // it shows, under the bar's shadow (the pointer is parked in the top left one).
        for corner in [LogicalRect::new(0, 1437, 3, 3), LogicalRect::new(2557, 1437, 3, 3)] {
            let seen = patch(&s, corner);
            assert!(seen.all_near(Rgb(255, 0, 0), 16), "the fullscreen window reaches the corner: {}", seen.describe());
        }

        // And it covers again, as large.
        s.ctl().tap("Alt+Tab");
        s.wait_window(|w| w.app_id == "full" && w.focused);
        wait_until("the bar to hide", PATIENCE, || (!bar_shown(&s)).then_some(()));
        s.wait_idle();
        assert_eq!(place(&s), whole, "covering again");
        Ok(())
    }
}

scenario! {
    /// FF-6: an X11 window that is fullscreen before it is mapped (`_NET_WM_STATE`, as SDL and
    /// Wine open a game that starts fullscreen) is fullscreen from its first frame: it has the
    /// whole output and covers it, the bar hidden. One that is maximized there opens maximized.
    /// (The state was left as the property it came in: the window said it was fullscreen, was
    /// placed as any new window, in the work area beside the bar, and could not resize itself,
    /// since a fullscreen window's size is the compositor's.)
    fn ff6_an_x11_window_mapped_fullscreen_has_the_whole_output() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().panel().floating_bar().xwayland().start()?;
        wait_until("XWayland", PATIENCE, || s.x_display().map(str::to_owned));
        let _game = s.spawn(&[
            "e2e-x11-window", "--class", "game", "--colour", "ff0000", "--size", "800x600", "--state", "fullscreen",
        ]);
        let game = s.wait_window(|w| w.app_id == "game" && w.visible && w.fullscreen);
        wait_until("the bar to hide", PATIENCE, || (!bar_shown(&s)).then_some(()));
        s.wait_idle();
        let game = s.wait_window(|w| w.id == game.id);
        assert_eq!(
            (game.geometry.x, game.geometry.y, game.geometry.width, game.geometry.height),
            (0, 0, 2560, 1440)
        );
        for corner in [LogicalRect::new(0, 1437, 3, 3), LogicalRect::new(2557, 1437, 3, 3)] {
            let seen = patch(&s, corner);
            assert!(seen.all_near(Rgb(255, 0, 0), 1), "it covers the output: {}", seen.describe());
        }

        let _editor = s.spawn(&[
            "e2e-x11-window", "--class", "editor", "--colour", "00ff00", "--size", "800x600", "--state", "maximized",
        ]);
        let editor = s.wait_window(|w| w.app_id == "editor" && w.visible && w.maximized);
        wait_until("the bar to show", PATIENCE, || bar_shown(&s).then_some(()));
        s.wait_idle();
        let editor = s.wait_window(|w| w.id == editor.id);
        let bar = s.panel_layout(OUT).bar.expect("the bar shows");
        assert_eq!((editor.frame.x, editor.frame.y, editor.frame.width), (0, 0, 2560), "maximized: {:?}", editor.frame);
        assert_eq!(editor.frame.height, bar.y, "down to the bar: {:?}", editor.frame);
        Ok(())
    }
}

scenario! {
    /// FF-7: a fullscreen window is as large as its output whatever that becomes: the output's
    /// scale goes from 1.5 to 1 and to 2 (a logical 3840 x 2160, then 1920 x 1080), and the
    /// window has all of it each time, as the maximized one has the work area. (Only the
    /// maximized windows were fitted again: the fullscreen one stayed 2560 x 1440, a part of the
    /// larger output and more than the smaller.)
    fn ff7_a_fullscreen_window_follows_its_outputs_size() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().panel().floating_bar().start()?;
        let _full = s.solid_window_with("full", [255, 0, 0], &["--fullscreen"]);
        let full = s.wait_window(|w| w.app_id == "full" && w.fullscreen && w.visible);
        let place = |s: &Session| {
            let window = s.wait_window(|w| w.id == full.id);
            (window.geometry.x, window.geometry.y, window.geometry.width, window.geometry.height)
        };
        s.wait_idle();
        assert_eq!(place(&s), (0, 0, 2560, 1440));
        for (scale, size) in [(1.0, (3840, 2160)), (2.0, (1920, 1080)), (1.5, (2560, 1440))] {
            s.ipc()
                .action(json!({ "configure-output": { "output": OUT, "scale": scale } }))
                .expect("configure-output");
            wait_until("the window to follow", PATIENCE, || {
                (place(&s) == (0, 0, size.0, size.1)).then_some(())
            });
            let logical = s.ipc().outputs()[0].logical;
            assert_eq!((logical.width, logical.height), size, "at scale {scale}");
            // And it covers: nothing of the desk beside it.
            let seen = patch(&s, LogicalRect::new(size.0 - 4, size.1 - 4, 3, 3));
            assert!(seen.all_near(Rgb(255, 0, 0), 1), "at scale {scale}: {}", seen.describe());
        }
        Ok(())
    }
}
