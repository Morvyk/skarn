//! ext-foreign-toplevel-list-v1: the window list taskbars, `lswt` and the portal read.
//!
//! Smithay's [`ForeignToplevelListState`] speaks the protocol. This module decides which of
//! Skarn's windows are toplevels and keeps one handle per listed window in step with it.
//!
//! A window is listed ([`Listing::listed`]) when it is alive and
//!
//! * an xdg toplevel whose surface has a buffer. `new_toplevel` maps a window into the space
//!   before its first commit so it can be placed, and a list must not show a window that was
//!   never drawn; a client that attaches a null buffer unmaps its window, which leaves the list
//!   again (and comes back with a new identifier when it maps again);
//! * a managed X11 window: in the space or minimized, which it is from `map_window_request` until
//!   it is unmapped. Override-redirect windows (menus, tooltips, drag icons) never are.
//!
//! Minimized windows stay listed: they are still toplevels, and a window being shared keeps its
//! source while it is minimized.
//!
//! The list is reconciled lazily. Event sites only mark it dirty
//! ([`CaptureState::toplevels_changed`](super::CaptureState::toplevels_changed) and
//! [`CaptureState::toplevel_committed`](super::CaptureState::toplevel_committed)): a root surface
//! commit that may have changed whether its window is listed, a title or app id change, an X11
//! window being mapped, and every window that closes (through
//! [`Skarn::on_window_closed`](crate::state::Skarn::on_window_closed)). The capture pass then runs
//! [`ToplevelTracker::sync`] once per loop turn: windows that became listed get a handle (their
//! title, app id and a fresh identifier go to every bound list), changed titles and app ids are
//! sent followed by one `done`, and windows that are no longer listed, for whatever reason, are
//! closed (`closed`, after which their handles are inert). A burst of changes costs one sync.
//!
//! # Titles and app ids
//!
//! The list sends titles and app ids clipped to [`MAX_TEXT`] bytes ([`clip`]). An event that does
//! not fit wayland-backend's 4096-byte message buffer is not refused: the client it was for is
//! disconnected, and Smithay sends a handle's title and app id again to every client that binds
//! the list later, so one long title would cut off every list client (taskbars, the portal) for
//! as long as the window exists. A Wayland client cannot set a title that long (its request has
//! the same limit), but an X11 window's title and class come from properties Smithay reads up
//! to 8 KiB, which can decode to three times as many bytes of UTF-8.
//!
//! # Identifiers
//!
//! Smithay picks 32 random alphanumerics for every new handle, so identifiers differ on every run
//! and are never reused. They are good for references within one session (picker results,
//! `skarn_portal_v1`, capture sources) and nothing else; restoring a window source after a
//! restart is the portal's job, matching the app id and title it reads from this list.

use std::{fmt, marker::PhantomData, sync::Arc};

use smithay::{
    backend::renderer::utils::with_renderer_surface_state,
    desktop::Window,
    reexports::{
        wayland_protocols::ext::foreign_toplevel_list::v1::server::{
            ext_foreign_toplevel_handle_v1::ExtForeignToplevelHandleV1, ext_foreign_toplevel_list_v1::ExtForeignToplevelListV1,
        },
        wayland_server::{protocol::wl_surface::WlSurface, Dispatch, DisplayHandle, GlobalDispatch},
    },
    utils::IsAlive,
    wayland::foreign_toplevel_list::{
        ForeignToplevelHandle, ForeignToplevelListGlobalData, ForeignToplevelListHandler, ForeignToplevelListState,
    },
};
use tracing::{debug, trace};

use super::policy::{client_class, may_list_toplevels};
use crate::{state::Skarn, window as win};

/// The identifier of a listed toplevel (`ext_foreign_toplevel_handle_v1.identifier`).
pub type ToplevelId = Arc<str>;

/// The longest title or app id the list sends, in bytes: far more than any window list shows,
/// and far below the 4083 bytes that still fit an event.
pub const MAX_TEXT: usize = 1024;

/// `text` cut to at most [`MAX_TEXT`] bytes, at the end of a character. The same text is always
/// cut the same way, so a clipped title that does not change is not sent again.
pub fn clip(mut text: String) -> String {
    if text.len() > MAX_TEXT {
        let mut end = MAX_TEXT;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    text
}

/// A listed toplevel, as the picker and the portal see it.
#[derive(Clone, Copy, Debug)]
pub struct ToplevelInfo<'a, W = Window> {
    /// Its identifier in the list.
    pub identifier: &'a ToplevelId,
    /// The window.
    pub window: &'a W,
    /// The title the list shows.
    pub title: &'a str,
    /// The application id the list shows (the class for an X11 window).
    pub app_id: &'a str,
    /// Its place in the order windows were listed: 1 for the first window listed in the session,
    /// larger for every window listed after it, never reused (a window listed again after a null
    /// buffer gets a new one, as it gets a new identifier). The IPC's `created_seq`; the window
    /// protocols announce their handles in this order, so that a client can pair a window of one
    /// list with the same window of another.
    pub listing_serial: u64,
}

/// What decides whether a window is listed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Listing {
    /// The window is gone: its client destroyed it or disconnected, or XWayland exited.
    Dead,
    /// An xdg toplevel; `buffer`: its surface has a buffer attached.
    Wayland { buffer: bool },
    /// An X11 window in the space or minimized.
    X11 { override_redirect: bool },
}

impl Listing {
    /// Whether a window in this state belongs in the list.
    pub fn listed(self) -> bool {
        match self {
            Listing::Dead => false,
            Listing::Wayland { buffer } => buffer,
            Listing::X11 { override_redirect } => !override_redirect,
        }
    }
}

/// What the toplevel list reads from a window: Skarn's [`Window`], or the tests' model of one.
pub trait ToplevelWindow: Clone + PartialEq {
    /// Its [`Listing`] right now.
    fn listing(&self) -> Listing;
    /// Its title.
    fn title(&self) -> String;
    /// Its application id.
    fn app_id(&self) -> String;
}

impl ToplevelWindow for Window {
    fn listing(&self) -> Listing {
        if !self.alive() {
            return Listing::Dead;
        }
        match self.toplevel() {
            Some(toplevel) => Listing::Wayland {
                buffer: has_buffer(toplevel.wl_surface()),
            },
            None => Listing::X11 {
                override_redirect: win::is_override_redirect(self),
            },
        }
    }

    fn title(&self) -> String {
        win::title(self)
    }

    fn app_id(&self) -> String {
        win::app_id(self)
    }
}

/// Whether `surface` has a buffer attached (as of its last commit).
fn has_buffer(surface: &WlSurface) -> bool {
    with_renderer_surface_state(surface, |state| state.buffer().is_some()).unwrap_or(false)
}

/// A listed window and what its handle last told the clients.
#[derive(Debug)]
struct Tracked<W> {
    identifier: ToplevelId,
    listing_serial: u64,
    window: W,
    handle: ForeignToplevelHandle,
    title: String,
    app_id: String,
}

impl<W> Tracked<W> {
    /// Sends what changed of the title and app id, then `done`.
    fn update(&mut self, title: String, app_id: String) {
        let mut changed = false;
        if self.title != title {
            self.handle.send_title(&title);
            self.title = title;
            changed = true;
        }
        if self.app_id != app_id {
            self.handle.send_app_id(&app_id);
            self.app_id = app_id;
            changed = true;
        }
        if changed {
            self.handle.send_done();
            trace!(
                identifier = &*self.identifier,
                title = self.title,
                app_id = self.app_id,
                "toplevel changed"
            );
        }
    }

    fn info(&self) -> ToplevelInfo<'_, W> {
        ToplevelInfo {
            identifier: &self.identifier,
            window: &self.window,
            title: &self.title,
            app_id: &self.app_id,
            listing_serial: self.listing_serial,
        }
    }
}

/// The ext-foreign-toplevel-list-v1 global and a handle for every listed window. `D` is the
/// compositor state its objects are dispatched to: Skarn, or a test's.
pub struct ToplevelTracker<W = Window, D = Skarn> {
    list: ForeignToplevelListState,
    /// The listed windows, in the order they were listed.
    toplevels: Vec<Tracked<W>>,
    /// Something may have changed since the last [`ToplevelTracker::sync`].
    dirty: bool,
    /// The [`ToplevelInfo::listing_serial`] of the last window listed; 0 before the first.
    last_serial: u64,
    _state: PhantomData<fn() -> D>,
}

impl<W: fmt::Debug, D> fmt::Debug for ToplevelTracker<W, D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToplevelTracker")
            .field("list", &self.list)
            .field("toplevels", &self.toplevels)
            .field("dirty", &self.dirty)
            .field("last_serial", &self.last_serial)
            .finish()
    }
}

impl<W, D> ToplevelTracker<W, D>
where
    W: ToplevelWindow,
    D: ForeignToplevelListHandler
        + GlobalDispatch<ExtForeignToplevelListV1, ForeignToplevelListGlobalData>
        + Dispatch<ExtForeignToplevelHandleV1, ForeignToplevelHandle>,
{
    /// Creates the global, visible to the clients [`may_list_toplevels`] allows: regular
    /// clients, the portal and its dialogs, but neither sandboxed clients nor XWayland.
    pub fn new(dh: &DisplayHandle) -> Self {
        ToplevelTracker {
            list: ForeignToplevelListState::new_with_filter::<D>(dh, |client| {
                may_list_toplevels(client_class(client))
            }),
            toplevels: Vec::new(),
            dirty: false,
            last_serial: 0,
            _state: PhantomData,
        }
    }

    /// The protocol state, for [`ForeignToplevelListHandler`].
    pub fn list_state(&mut self) -> &mut ForeignToplevelListState {
        &mut self.list
    }

    /// Asks for a [`ToplevelTracker::sync`] in the next capture pass.
    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    /// Whether something may have changed since the last [`ToplevelTracker::sync`].
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Whether `window` is listed (as of the last [`ToplevelTracker::sync`]).
    pub fn contains(&self, window: &W) -> bool {
        self.toplevels.iter().any(|tracked| tracked.window == *window)
    }

    /// Reconciles the list with the compositor's `windows` (the space's elements followed by
    /// the minimized windows): lists what became listable, updates titles and app ids, and
    /// closes every handle whose window is not among the listable `windows` any more.
    pub fn sync<'a>(&mut self, windows: impl IntoIterator<Item = &'a W>)
    where
        W: 'a,
    {
        self.dirty = false;
        let mut listed: Vec<&W> = Vec::new();
        for window in windows {
            if window.listing().listed() && !listed.contains(&window) {
                listed.push(window);
            }
        }

        let list = &mut self.list;
        self.toplevels.retain(|tracked| {
            if listed.contains(&&tracked.window) {
                return true;
            }
            list.remove_toplevel(&tracked.handle);
            debug!(identifier = &*tracked.identifier, "toplevel closed");
            false
        });

        for window in listed {
            let (title, app_id) = (clip(window.title()), clip(window.app_id()));
            match self.toplevels.iter_mut().find(|tracked| tracked.window == *window) {
                Some(tracked) => tracked.update(title, app_id),
                None => {
                    let handle = self.list.new_toplevel::<D>(title.as_str(), app_id.as_str());
                    let identifier: ToplevelId = handle.identifier().into();
                    self.last_serial += 1;
                    let listing_serial = self.last_serial;
                    debug!(identifier = &*identifier, listing_serial, title, app_id, "toplevel listed");
                    self.toplevels.push(Tracked {
                        identifier,
                        listing_serial,
                        window: window.clone(),
                        handle,
                        title,
                        app_id,
                    });
                }
            }
        }
    }

    /// The listed toplevel with `identifier`.
    pub fn get(&self, identifier: &str) -> Option<ToplevelInfo<'_, W>> {
        self.toplevels
            .iter()
            .find(|tracked| &*tracked.identifier == identifier)
            .map(Tracked::info)
    }

    /// Every listed toplevel, in the order they were listed.
    pub fn iter(&self) -> impl Iterator<Item = ToplevelInfo<'_, W>> + '_ {
        self.toplevels.iter().map(Tracked::info)
    }
}

impl ForeignToplevelListHandler for Skarn {
    fn foreign_toplevel_list_state(&mut self) -> &mut ForeignToplevelListState {
        self.capture.toplevels.list_state()
    }
}
crate::dispatch::delegate_foreign_toplevel_list!(Skarn);

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use smithay::reexports::wayland_server::Display;

    use super::*;

    /// A window of the model: what `listing`, `title` and `app_id` return can be changed while
    /// the tracker holds a clone, as with a real [`Window`].
    #[derive(Clone, Debug)]
    struct Model(Rc<RefCell<ModelState>>);

    #[derive(Debug)]
    struct ModelState {
        listing: Listing,
        title: String,
        app_id: String,
    }

    impl Model {
        fn new(listing: Listing, title: &str, app_id: &str) -> Self {
            Model(Rc::new(RefCell::new(ModelState {
                listing,
                title: title.into(),
                app_id: app_id.into(),
            })))
        }

        /// An xdg toplevel that has drawn.
        fn wayland(title: &str, app_id: &str) -> Self {
            Model::new(Listing::Wayland { buffer: true }, title, app_id)
        }

        fn set(&self, f: impl FnOnce(&mut ModelState)) {
            f(&mut self.0.borrow_mut());
        }
    }

    impl PartialEq for Model {
        fn eq(&self, other: &Self) -> bool {
            Rc::ptr_eq(&self.0, &other.0)
        }
    }

    impl ToplevelWindow for Model {
        fn listing(&self) -> Listing {
            self.0.borrow().listing
        }

        fn title(&self) -> String {
            self.0.borrow().title.clone()
        }

        fn app_id(&self) -> String {
            self.0.borrow().app_id.clone()
        }
    }

    fn tracker(display: &Display<Skarn>) -> ToplevelTracker<Model> {
        ToplevelTracker::new(&display.handle())
    }

    /// The handle a list client would hold for `window`.
    fn handle(tracker: &ToplevelTracker<Model>, window: &Model) -> ForeignToplevelHandle {
        tracker
            .toplevels
            .iter()
            .find(|tracked| tracked.window == *window)
            .map(|tracked| tracked.handle.clone())
            .expect("the window is listed")
    }

    fn titles(tracker: &ToplevelTracker<Model>) -> Vec<&str> {
        tracker.iter().map(|info| info.title).collect()
    }

    #[test]
    fn only_drawn_toplevels_and_managed_x11_windows_are_listed() {
        assert!(!Listing::Dead.listed());
        assert!(!Listing::Wayland { buffer: false }.listed(), "nothing before the first buffer");
        assert!(Listing::Wayland { buffer: true }.listed());
        assert!(Listing::X11 { override_redirect: false }.listed());
        assert!(!Listing::X11 { override_redirect: true }.listed(), "menus and tooltips");
    }

    #[test]
    fn a_toplevel_is_listed_once_it_has_a_buffer() {
        let display = Display::<Skarn>::new().unwrap();
        let mut tracker = tracker(&display);
        let window = Model::new(Listing::Wayland { buffer: false }, "Editor", "org.example.Editor");

        tracker.sync([&window]);
        assert!(tracker.iter().next().is_none(), "mapped into the space, but not drawn yet");
        assert!(!tracker.contains(&window));

        window.set(|state| state.listing = Listing::Wayland { buffer: true });
        tracker.sync([&window]);
        let info = tracker.iter().next().expect("listed after its first buffer");
        assert_eq!((info.title, info.app_id), ("Editor", "org.example.Editor"));
        assert!(tracker.contains(&window));
    }

    #[test]
    fn x11_windows_are_listed_but_not_their_menus() {
        let display = Display::<Skarn>::new().unwrap();
        let mut tracker = tracker(&display);
        let managed = Model::new(Listing::X11 { override_redirect: false }, "xterm", "XTerm");
        let menu = Model::new(Listing::X11 { override_redirect: true }, "", "XTerm");

        tracker.sync([&managed, &menu]);
        assert_eq!(titles(&tracker), ["xterm"]);
        assert!(!tracker.contains(&menu));
    }

    #[test]
    fn titles_and_app_ids_follow_the_window() {
        let display = Display::<Skarn>::new().unwrap();
        let mut tracker = tracker(&display);
        let window = Model::wayland("~", "foot");
        tracker.sync([&window]);
        let listed = handle(&tracker, &window);
        let identifier = listed.identifier();

        window.set(|state| state.title = "~/src".into());
        tracker.sync([&window]);
        assert_eq!(listed.title(), "~/src", "the handle clients hold sees the new title");
        window.set(|state| state.app_id = "org.codeberg.dnkl.foot".into());
        tracker.sync([&window]);
        assert_eq!(listed.app_id(), "org.codeberg.dnkl.foot");

        let info = tracker.iter().next().unwrap();
        assert_eq!((info.title, info.app_id), ("~/src", "org.codeberg.dnkl.foot"));
        assert_eq!(&**info.identifier, identifier, "a change keeps the identifier");
        assert!(!listed.is_closed());
    }

    #[test]
    fn vanished_windows_are_closed() {
        let display = Display::<Skarn>::new().unwrap();
        let mut tracker = tracker(&display);
        let (a, b, c) = (Model::wayland("a", "a"), Model::wayland("b", "b"), Model::wayland("c", "c"));
        tracker.sync([&a, &b, &c]);
        let (handle_a, handle_b, handle_c) = (handle(&tracker, &a), handle(&tracker, &b), handle(&tracker, &c));

        // `a` was destroyed (dead, and gone from the space); `b` is dead but still passed in, as
        // a window whose client disconnected can be until the space is refreshed.
        b.set(|state| state.listing = Listing::Dead);
        tracker.sync([&b, &c]);
        assert!(handle_a.is_closed() && handle_b.is_closed());
        assert!(!handle_c.is_closed());
        assert_eq!(titles(&tracker), ["c"]);
        assert!(tracker.get(&handle_a.identifier()).is_none());

        // A null buffer unmaps it: closed as well.
        c.set(|state| state.listing = Listing::Wayland { buffer: false });
        tracker.sync([&c]);
        assert!(handle_c.is_closed());
        assert!(tracker.iter().next().is_none());
    }

    #[test]
    fn a_window_mapped_again_gets_a_new_identifier() {
        let display = Display::<Skarn>::new().unwrap();
        let mut tracker = tracker(&display);
        let window = Model::wayland("a", "a");
        tracker.sync([&window]);
        let first = handle(&tracker, &window);

        window.set(|state| state.listing = Listing::Wayland { buffer: false });
        tracker.sync([&window]);
        window.set(|state| state.listing = Listing::Wayland { buffer: true });
        tracker.sync([&window]);
        let second = handle(&tracker, &window);
        assert!(first.is_closed() && !second.is_closed());
        assert_ne!(first.identifier(), second.identifier());
    }

    #[test]
    fn minimized_windows_stay_listed() {
        let display = Display::<Skarn>::new().unwrap();
        let mut tracker = tracker(&display);
        let (shown, minimized) = (Model::wayland("shown", "a"), Model::wayland("minimized", "b"));
        tracker.sync([&minimized, &shown]);
        let listed = handle(&tracker, &minimized);

        // Minimizing moves the window out of the space to the end of what the pass hands in
        // (the space's elements, then `Skarn::minimized`).
        tracker.sync([&shown, &minimized]);
        assert!(!listed.is_closed());
        assert!(tracker.get(&listed.identifier()).is_some_and(|info| *info.window == minimized));
        assert_eq!(titles(&tracker), ["minimized", "shown"]);
    }

    #[test]
    fn listing_order_is_creation_order_and_duplicates_are_listed_once() {
        let display = Display::<Skarn>::new().unwrap();
        let mut tracker = tracker(&display);
        let (a, b, c) = (Model::wayland("a", "a"), Model::wayland("b", "b"), Model::wayland("c", "c"));
        tracker.sync([&b, &a]);
        // Raising `a` above `b` reorders the space, not the list; `c` is new and goes last.
        tracker.sync([&a, &c, &b, &c]);
        assert_eq!(titles(&tracker), ["b", "a", "c"]);
    }

    #[test]
    fn listing_serials_increase_in_listing_order_and_are_never_reused() {
        let display = Display::<Skarn>::new().unwrap();
        let mut tracker = tracker(&display);
        let serials = |tracker: &ToplevelTracker<Model>| -> Vec<u64> {
            tracker.iter().map(|info| info.listing_serial).collect()
        };
        let (a, b, c) = (Model::wayland("a", "a"), Model::wayland("b", "b"), Model::wayland("c", "c"));
        tracker.sync([&b, &a]);
        assert_eq!(serials(&tracker), [1, 2], "the first window listed is 1");
        // Restacking changes nothing; a new window comes after every earlier one.
        tracker.sync([&a, &c, &b]);
        assert_eq!(titles(&tracker), ["b", "a", "c"]);
        assert_eq!(serials(&tracker), [1, 2, 3]);

        // A window that goes and comes back is listed anew, after everything listed before;
        // the serials of windows that are gone are not handed out again.
        a.set(|state| state.listing = Listing::Wayland { buffer: false });
        tracker.sync([&a, &b, &c]);
        a.set(|state| state.listing = Listing::Wayland { buffer: true });
        tracker.sync([&a, &b, &c]);
        assert_eq!(titles(&tracker), ["b", "c", "a"]);
        assert_eq!(serials(&tracker), [1, 3, 4]);
        tracker.sync([&c]);
        let d = Model::wayland("d", "d");
        tracker.sync([&c, &d]);
        assert_eq!(serials(&tracker), [3, 5]);

        // Strictly increasing in the list's order, whatever happened.
        let serials = serials(&tracker);
        assert!(serials.windows(2).all(|pair| pair[0] < pair[1]), "{serials:?}");
    }

    #[test]
    fn identifiers_are_random_alphanumerics() {
        let display = Display::<Skarn>::new().unwrap();
        let mut tracker = tracker(&display);
        let windows: Vec<Model> = (0..8).map(|n| Model::wayland(&n.to_string(), "app")).collect();
        tracker.sync(&windows);
        for (info, window) in tracker.iter().zip(&windows) {
            assert_eq!(info.identifier.len(), 32);
            assert!(info.identifier.chars().all(|c| c.is_ascii_alphanumeric()), "{}", info.identifier);
            assert!(tracker.get(info.identifier).is_some_and(|found| found.window == window));
        }
        let identifiers: Vec<&str> = tracker.iter().map(|info| &**info.identifier).collect();
        let mut unique = identifiers.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), identifiers.len());
    }

    #[test]
    fn long_texts_are_clipped_at_the_end_of_a_character() {
        assert_eq!(clip("xterm".into()), "xterm");
        assert_eq!(clip("a".repeat(MAX_TEXT)).len(), MAX_TEXT, "a text that fits is kept whole");
        assert_eq!(clip("a".repeat(5000)), "a".repeat(MAX_TEXT));
        // Three-byte characters from the third byte on: 1024 is inside one, 1022 ends one.
        let euros = format!("xy{}", "€".repeat(1666));
        assert_eq!(euros.len(), 5000);
        let clipped = clip(euros.clone());
        assert_eq!(clipped.len(), 1022);
        assert!(euros.starts_with(&clipped));
        assert_eq!(clip(clipped.clone()), clipped, "clipping is idempotent");
    }

    #[test]
    fn the_list_sends_clipped_titles_and_app_ids() {
        let display = Display::<Skarn>::new().unwrap();
        let mut tracker = tracker(&display);
        let window = Model::new(Listing::X11 { override_redirect: false }, &"t".repeat(5000), &"c".repeat(4084));
        tracker.sync([&window]);
        let listed = handle(&tracker, &window);
        assert_eq!((listed.title().len(), listed.app_id().len()), (MAX_TEXT, MAX_TEXT));
        let info = tracker.iter().next().unwrap();
        assert_eq!((info.title.len(), info.app_id.len()), (MAX_TEXT, MAX_TEXT), "what the picker sees");

        // A change past the limit is no change.
        window.set(|state| state.title.push_str("more"));
        tracker.sync([&window]);
        assert_eq!(listed.title(), "t".repeat(MAX_TEXT));
        // A change within it is.
        window.set(|state| state.title = "short".into());
        tracker.sync([&window]);
        assert_eq!(listed.title(), "short");
    }

    #[test]
    fn dirty_marks_are_cleared_by_a_sync() {
        let display = Display::<Skarn>::new().unwrap();
        let mut tracker = tracker(&display);
        assert!(!tracker.is_dirty());
        tracker.mark_dirty();
        assert!(tracker.is_dirty());
        tracker.sync(std::iter::empty());
        assert!(!tracker.is_dirty());
    }
}
