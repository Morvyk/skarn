//! The window a portal request names as its parent.
//!
//! An application that asks the portal for something (a screencast, shortcuts, a file dialog)
//! names the window it asks from as `parent_window`, in xdg-desktop-portal's syntax, and the
//! portal hands the string on unchanged. Skarn puts the picker or dialog where that window is:
//! on its output, and a dialog client's windows over it and above it.
//!
//! | Identifier       | Window                                                             |
//! |------------------|--------------------------------------------------------------------|
//! | `wayland:HANDLE` | the toplevel its client exported through xdg-foreign as `HANDLE`   |
//! | `x11:XID`        | the X11 window `XID`, hexadecimal, with or without `0x`            |
//! | `""`             | none: the application has no window, or did not say which          |
//!
//! An identifier that names no live window is not an error but a request without a parent, as
//! the protocol says: the window may have closed since, or the application passed something
//! Skarn cannot know. Pickers and dialogs then use the focused window's output.
//!
//! # Wayland
//!
//! A Wayland client cannot name its own surface to another process. xdg-foreign lets it export
//! a toplevel under a handle the compositor makes up, which the client then gives the portal.
//! Skarn does not implement xdg-foreign yet, so no client holds a handle Skarn made and every
//! `wayland:` identifier resolves to nothing; the handle is looked up in one place,
//! [`Skarn::wayland_parent`], once it does.
//!
//! # X11
//!
//! An X11 application passes the id of its toplevel window, which is a window Skarn manages
//! ([`window::x11_window_id`]), mapped or minimized. One of its dialogs is a managed window as
//! well and resolves to itself: an application asking from a dialog wants its picker over the
//! dialog. Menus and tooltips (override-redirect windows) are never parents; one of them resolves
//! to the window its `WM_TRANSIENT_FOR` names, which is where the action chosen from the menu
//! belongs. Windows inside a toplevel (a widget with an X window of its own, such as a
//! terminal's text area) resolve to nothing: the window manager only sees the windows at the top
//! level, and finding the toplevel of another would take a query to the X server that the
//! compositor has to wait for, while XWayland may itself be waiting for the compositor. The
//! toolkits pass their toplevel's id anyway.

use smithay::desktop::Window;
use tracing::debug;

use crate::{state::Skarn, window};

/// How many override-redirect windows deep `WM_TRANSIENT_FOR` is followed to a managed window:
/// a submenu may be transient for the menu it opened from. The limit ends a loop.
const MAX_TRANSIENT_HOPS: usize = 8;

/// A well-formed `parent_window` identifier (see the [module docs](self)).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ParentWindow<'a> {
    /// `wayland:HANDLE`: a toplevel exported through xdg-foreign.
    Wayland(&'a str),
    /// `x11:XID`: an X11 window.
    X11(u32),
}

impl<'a> ParentWindow<'a> {
    /// Parses a `parent_window` identifier. `None` for the empty string and anything malformed:
    /// an unknown prefix (the prefixes are lower case), an empty handle, or an XID that is not
    /// hexadecimal digits after an optional `0x` or `0X` (no sign, no spaces), does not fit 32
    /// bits or is 0, which is X11's `None` and never a window.
    fn parse(id: &'a str) -> Option<Self> {
        if let Some(handle) = id.strip_prefix("wayland:") {
            return (!handle.is_empty()).then_some(ParentWindow::Wayland(handle));
        }
        let xid = id.strip_prefix("x11:")?;
        let digits = xid.strip_prefix("0x").or_else(|| xid.strip_prefix("0X")).unwrap_or(xid);
        // `from_str_radix` would take a leading `+` as well.
        if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        u32::from_str_radix(digits, 16)
            .ok()
            .filter(|&xid| xid != 0)
            .map(ParentWindow::X11)
    }
}

/// What finding an X11 parent looks at in a window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct X11Info {
    /// Its window id.
    id: u32,
    /// A menu, tooltip or drag icon, which is never a parent itself.
    override_redirect: bool,
    /// The window it belongs to (`WM_TRANSIENT_FOR`).
    transient_for: Option<u32>,
}

impl X11Info {
    /// `None` for a Wayland window.
    fn of(window: &Window) -> Option<Self> {
        Some(X11Info {
            id: window::x11_window_id(window)?,
            override_redirect: window::is_override_redirect(window),
            transient_for: window::x11_transient_for(window),
        })
    }
}

/// The window among `windows` that the X11 window `xid` resolves to: the managed window with
/// that id, or for an override-redirect window the managed window its `WM_TRANSIENT_FOR` chain
/// ends at.
fn find_x11_parent<W>(windows: &[(W, X11Info)], xid: u32) -> Option<&W> {
    let mut xid = xid;
    for _ in 0..=MAX_TRANSIENT_HOPS {
        let (window, info) = windows.iter().find(|(_, info)| info.id == xid)?;
        if !info.override_redirect {
            return Some(window);
        }
        xid = info.transient_for?;
    }
    None
}

impl Skarn {
    /// The window a portal request names as its parent (see the [module docs](self)): a live
    /// window, mapped or minimized. `None` for `""`, a malformed identifier and one that names
    /// no window Skarn has, which callers treat alike, as a request without a parent.
    // Called by the screencast picker and the dialog clients, which do not exist yet.
    #[allow(dead_code)]
    pub fn resolve_parent_window(&self, id: &str) -> Option<Window> {
        let Some(parsed) = ParentWindow::parse(id) else {
            if !id.is_empty() {
                debug!(parent_window = id, "malformed parent window identifier, ignored");
            }
            return None;
        };
        let parent = match parsed {
            ParentWindow::Wayland(handle) => self.wayland_parent(handle),
            ParentWindow::X11(xid) => self.x11_parent(xid),
        };
        match &parent {
            Some(window) => debug!(
                parent_window = id,
                app_id = window::app_id(window),
                title = window::title(window),
                "parent window resolved"
            ),
            None => debug!(parent_window = id, "parent window not found"),
        }
        parent
    }

    /// The window of the toplevel its client exported as `handle` through xdg-foreign.
    ///
    /// Always `None` for now: Skarn has no xdg-foreign exporter, so `handle` cannot be one it
    /// made. With the exporter, this looks the handle up in its table and returns the window of
    /// the exported surface through [`Skarn::window_for_surface_tree`] rather than
    /// [`Skarn::window_for_surface`], since `zxdg_exporter_v1` (GTK 3's) exports any surface
    /// with a role, not only a toplevel's.
    fn wayland_parent(&self, _handle: &str) -> Option<Window> {
        None
    }

    /// The managed X11 window `xid` names, mapped or minimized, or the one a menu or tooltip
    /// with that id belongs to.
    fn x11_parent(&self, xid: u32) -> Option<Window> {
        let windows: Vec<_> = self
            .space
            .elements()
            .chain(self.minimized.iter().map(|minimized| &minimized.window))
            .filter_map(|window| Some((window, X11Info::of(window)?)))
            .collect();
        find_x11_parent(&windows, xid).map(|&window| window.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(id: &str) -> Option<ParentWindow<'_>> {
        ParentWindow::parse(id)
    }

    /// A managed X11 window: a toplevel or a dialog.
    fn managed(id: u32, transient_for: Option<u32>) -> X11Info {
        X11Info {
            id,
            override_redirect: false,
            transient_for,
        }
    }

    /// An override-redirect window: a menu or a tooltip.
    fn menu(id: u32, transient_for: Option<u32>) -> X11Info {
        X11Info {
            id,
            override_redirect: true,
            transient_for,
        }
    }

    #[test]
    fn wayland_handles_are_passed_on_as_they_are() {
        assert_eq!(
            parse("wayland:Rj9sT2kq0bXhYw8LmN3pZ5aV7cD1eF4g"),
            Some(ParentWindow::Wayland("Rj9sT2kq0bXhYw8LmN3pZ5aV7cD1eF4g"))
        );
        // The handle is the compositor's to judge: anything after the prefix is looked up.
        assert_eq!(parse("wayland:x11:1a"), Some(ParentWindow::Wayland("x11:1a")));
        assert_eq!(parse("wayland:"), None);
    }

    #[test]
    fn x11_ids_are_hexadecimal_with_or_without_0x() {
        for id in [
            "x11:1a00003",
            "x11:0x1a00003",
            "x11:0X1A00003",
            "x11:1A00003",
            "x11:0x01a00003",
        ] {
            assert_eq!(parse(id), Some(ParentWindow::X11(0x1a0_0003)), "{id}");
        }
        assert_eq!(parse("x11:1"), Some(ParentWindow::X11(1)));
        assert_eq!(parse("x11:ffffffff"), Some(ParentWindow::X11(u32::MAX)));
        // Leading zeros do not count towards the width.
        assert_eq!(
            parse("x11:0x0000000000000000400001"),
            Some(ParentWindow::X11(0x40_0001))
        );
    }

    #[test]
    fn x11_ids_wider_than_32_bits_name_no_window() {
        assert_eq!(parse("x11:100000000"), None);
        assert_eq!(parse("x11:0x1ffffffff"), None);
        assert_eq!(parse(&format!("x11:{}", "f".repeat(64))), None);
    }

    #[test]
    fn garbage_names_no_window() {
        let garbage = [
            // No parent at all.
            "",
            // Unknown or misspelt prefixes, and ids without one.
            "x11",
            "wayland",
            "X11:1a00003",
            "Wayland:abc",
            "xid:1a00003",
            "1a00003",
            "0x1a00003",
            // An X11 id that is empty, not hexadecimal, signed or padded.
            "x11:",
            "x11:0x",
            "x11:0x0x1a",
            "x11:1a00003g",
            "x11:window",
            "x11:+1a00003",
            "x11:-1a00003",
            "x11: 1a00003",
            "x11:1a00003 ",
            "x11:1a00003\n",
            // X11's `None`.
            "x11:0",
            "x11:0x00000000",
        ];
        for id in garbage {
            assert_eq!(parse(id), None, "{id:?}");
        }
    }

    #[test]
    fn managed_x11_windows_are_their_own_parents() {
        let windows = [
            ("xterm", managed(0x40_0001, None)),
            // A dialog: a managed window of its own, so its id names it and not its owner.
            ("gimp export", managed(0x60_0010, Some(0x60_0001))),
            ("gimp", managed(0x60_0001, None)),
        ];
        assert_eq!(find_x11_parent(&windows, 0x40_0001), Some(&"xterm"));
        assert_eq!(find_x11_parent(&windows, 0x60_0010), Some(&"gimp export"));
        assert_eq!(find_x11_parent(&windows, 0x60_0001), Some(&"gimp"));
        assert_eq!(find_x11_parent(&windows, 0x40_0002), None);
    }

    #[test]
    fn menus_resolve_to_the_window_they_belong_to() {
        let windows = [
            ("gimp", managed(0x60_0001, None)),
            ("file menu", menu(0x60_0020, Some(0x60_0001))),
            ("recent submenu", menu(0x60_0021, Some(0x60_0020))),
        ];
        assert_eq!(find_x11_parent(&windows, 0x60_0020), Some(&"gimp"));
        assert_eq!(find_x11_parent(&windows, 0x60_0021), Some(&"gimp"));
    }

    #[test]
    fn menus_without_a_managed_owner_name_no_window() {
        let windows = [
            ("tooltip", menu(0x60_0030, None)),
            // Transient for a window Skarn does not have (an unmapped leader window).
            ("stray menu", menu(0x60_0031, Some(0x60_0002))),
            // Transient for each other.
            ("loop a", menu(0x60_0040, Some(0x60_0041))),
            ("loop b", menu(0x60_0041, Some(0x60_0040))),
        ];
        for xid in [0x60_0030, 0x60_0031, 0x60_0040, 0x60_0041] {
            assert_eq!(find_x11_parent(&windows, xid), None, "{xid:#x}");
        }
    }

    #[test]
    fn transient_chains_are_followed_only_so_deep() {
        // A toplevel under a chain of menus, each transient for the one before: the menu
        // `MAX_TRANSIENT_HOPS` hops away finds it, the one after does not.
        let mut windows = vec![("toplevel", managed(1, None))];
        let deepest = 2 + MAX_TRANSIENT_HOPS as u32;
        windows.extend((2..=deepest).map(|id| ("menu", menu(id, Some(id - 1)))));
        assert_eq!(find_x11_parent(&windows, deepest - 1), Some(&"toplevel"));
        assert_eq!(find_x11_parent(&windows, deepest), None);
    }
}
