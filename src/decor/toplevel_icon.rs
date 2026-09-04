//! `xdg_toplevel_icon_v1`: the icon a client sets for its own window, shown on the left of the
//! titlebar (see [`crate::decor`]).
//!
//! # Why this is implemented here
//!
//! The protocol asks clients to keep every icon buffer alive for as long as the
//! `xdg_toplevel_icon_v1` object exists, and lets the compositor kill a client that does not
//! with a `no_buffer` error. Smithay's implementation does exactly that: it watches each
//! buffer and raises the error the moment it is destroyed. Chromium (and everything built on
//! it) frees the buffer as soon as the icon has been set and keeps the icon object, so it is
//! disconnected the instant it sets a window icon.
//!
//! Skarn copies the pixels out of the buffer in `add_buffer` instead — they are small, and
//! capped at [`MAX_ICON_EDGE`](super::MAX_ICON_EDGE) — and never looks at the client's buffer
//! again, so the lifetime rule has nothing to enforce and no client can be killed by it. The
//! copy also takes the decode off the commit path: by the time a frame is drawn the icon is
//! already an [`Image`]. Everything else the protocol requires is enforced: a buffer that is
//! not `wl_shm` or not square is an `invalid_buffer` error, and changing an icon after it has
//! been assigned to a toplevel is an `immutable` error.

use std::sync::{Arc, Mutex, PoisonError};

use smithay::{
    reexports::{
        wayland_protocols::xdg::{
            shell::server::xdg_toplevel::XdgToplevel,
            toplevel_icon::v1::server::{
                xdg_toplevel_icon_manager_v1::{self, XdgToplevelIconManagerV1},
                xdg_toplevel_icon_v1::{self, XdgToplevelIconV1},
            },
        },
        wayland_server::{
            protocol::wl_surface::WlSurface, Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
        },
    },
    wayland::{
        compositor::{with_states, Cacheable},
        shm::with_buffer_contents,
    },
};
use tracing::debug;

use super::{image_from_shm, with_decoration, Image};
use crate::state::Skarn;

/// The icon sizes clients are asked to provide: the titlebar slot at scale 1 and 2, plus the
/// sizes icon themes usually ship.
pub const ICON_SIZES: [i32; 6] = [16, 22, 24, 32, 48, 64];

/// One icon: a theme name, pixel buffers, or both. Empty means "use the default icon".
#[derive(Debug, Default)]
pub struct Icon {
    /// The theme icon name, looked up like any other (`set_name`).
    pub name: Option<String>,
    /// The pixels the client provided, as (edge size in pixels, buffer scale, image).
    buffers: Vec<(u32, i32, Arc<Image>)>,
}

impl Icon {
    /// Whether the icon carries nothing: the toplevel falls back to its application icon.
    pub fn is_empty(&self) -> bool {
        self.name.is_none() && self.buffers.is_empty()
    }

    /// Adds one buffer's pixels, replacing an entry of the same size and scale as the
    /// protocol requires ("data from the last request overrides the preexisting pixel data").
    fn add(&mut self, size: u32, scale: i32, image: Arc<Image>) {
        match self.buffers.iter_mut().find(|(s, sc, _)| *s == size && *sc == scale) {
            Some(entry) => entry.2 = image,
            None => self.buffers.push((size, scale, image)),
        }
    }

    /// The (edge size in pixels, image) pairs the decoration cache picks from.
    pub fn images(&self) -> Vec<(u32, Arc<Image>)> {
        self.buffers
            .iter()
            .map(|(size, _, image)| (*size, image.clone()))
            .collect()
    }
}

/// The icon a toplevel has from its next commit. `set_icon` is double buffered, so it is kept
/// in the surface's cached state like the rest of the toplevel's state.
#[derive(Debug, Default, Clone)]
pub struct ToplevelIconCachedState {
    /// The assigned icon, shared with every toplevel the same icon object was set on.
    pub icon: Option<Arc<Icon>>,
}

impl Cacheable for ToplevelIconCachedState {
    fn commit(&mut self, _dh: &DisplayHandle) -> Self {
        // The icon stays until the client changes it, so the pending state is kept.
        self.clone()
    }

    fn merge_into(self, into: &mut Self, _dh: &DisplayHandle) {
        *into = self;
    }
}

/// The icon of `surface` as it stands after its last commit.
pub fn icon_of(surface: &WlSurface) -> Option<Arc<Icon>> {
    with_states(surface, |states| {
        states.cached_state.get::<ToplevelIconCachedState>().current().icon.clone()
    })
}

/// An `xdg_toplevel_icon_v1` while its client is still filling it in.
#[derive(Debug, Default)]
struct IconBuilder {
    icon: Icon,
    /// The snapshot taken by the first `set_icon`; the object is immutable from then on.
    frozen: Option<Arc<Icon>>,
}

impl IconBuilder {
    /// Whether the icon has been assigned to a toplevel (and may no longer change).
    fn is_frozen(&self) -> bool {
        self.frozen.is_some()
    }

    /// The immutable icon, taken on the first `set_icon` and shared by every later one.
    fn freeze(&mut self) -> Arc<Icon> {
        self.frozen
            .get_or_insert_with(|| Arc::new(std::mem::take(&mut self.icon)))
            .clone()
    }
}

/// User data of an `xdg_toplevel_icon_v1`.
#[derive(Debug, Default)]
pub struct IconUserData(Mutex<IconBuilder>);

impl IconUserData {
    fn lock(&self) -> std::sync::MutexGuard<'_, IconBuilder> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl GlobalDispatch<XdgToplevelIconManagerV1, ()> for Skarn {
    fn bind(
        _state: &mut Skarn,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<XdgToplevelIconManagerV1>,
        _global_data: &(),
        data_init: &mut DataInit<'_, Skarn>,
    ) {
        let manager = data_init.init(resource, ());
        for size in ICON_SIZES {
            manager.icon_size(size);
        }
        manager.done();
    }
}

impl Dispatch<XdgToplevelIconManagerV1, ()> for Skarn {
    fn request(
        state: &mut Skarn,
        _client: &Client,
        _resource: &XdgToplevelIconManagerV1,
        request: xdg_toplevel_icon_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Skarn>,
    ) {
        match request {
            xdg_toplevel_icon_manager_v1::Request::CreateIcon { id } => {
                data_init.init(id, IconUserData::default());
            }
            xdg_toplevel_icon_manager_v1::Request::SetIcon { toplevel, icon } => {
                state.set_toplevel_icon(&toplevel, icon.as_ref());
            }
            xdg_toplevel_icon_manager_v1::Request::Destroy => {}
            _ => {}
        }
    }
}

impl Dispatch<XdgToplevelIconV1, IconUserData> for Skarn {
    fn request(
        _state: &mut Skarn,
        _client: &Client,
        resource: &XdgToplevelIconV1,
        request: xdg_toplevel_icon_v1::Request,
        data: &IconUserData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Skarn>,
    ) {
        let mut builder = data.lock();
        match request {
            xdg_toplevel_icon_v1::Request::SetName { icon_name } => {
                if builder.is_frozen() {
                    resource.post_error(
                        xdg_toplevel_icon_v1::Error::Immutable,
                        "the icon has already been set on a toplevel",
                    );
                    return;
                }
                builder.icon.name = Some(icon_name);
            }
            xdg_toplevel_icon_v1::Request::AddBuffer { buffer, scale } => {
                if builder.is_frozen() {
                    resource.post_error(
                        xdg_toplevel_icon_v1::Error::Immutable,
                        "the icon has already been set on a toplevel",
                    );
                    return;
                }
                match with_buffer_contents(&buffer, |_, _, data| (data.width, data.height)) {
                    Err(_) => resource.post_error(
                        xdg_toplevel_icon_v1::Error::InvalidBuffer,
                        "an icon buffer must be backed by wl_shm",
                    ),
                    Ok((width, height)) if width != height => resource.post_error(
                        xdg_toplevel_icon_v1::Error::InvalidBuffer,
                        format!("an icon buffer must be square (got {width}x{height})"),
                    ),
                    Ok((width, _)) => match image_from_shm(&buffer) {
                        // The pixels are copied here and the client's buffer is never looked
                        // at again, so it may destroy it whenever it likes.
                        Some(image) => builder.icon.add(image.width, scale.max(1), Arc::new(image)),
                        // A format or a size the compositor does not take: the icon simply
                        // does not get this buffer (the protocol has no error for it, and a
                        // window icon is never worth disconnecting a client over).
                        None => debug!(width, scale, "ignoring an unusable toplevel icon buffer"),
                    },
                }
            }
            xdg_toplevel_icon_v1::Request::Destroy => {}
            _ => {}
        }
    }
}

impl Skarn {
    /// Applies `xdg_toplevel_icon_manager_v1.set_icon`: the icon becomes the surface's pending
    /// state and is picked up by [`Skarn::refresh_window_icon`] after the next commit.
    fn set_toplevel_icon(&mut self, toplevel: &XdgToplevel, icon: Option<&XdgToplevelIconV1>) {
        let Some(surface) = self
            .xdg_shell_state
            .get_toplevel(toplevel)
            .map(|toplevel| toplevel.wl_surface().clone())
        else {
            debug!("an icon was set on an unknown toplevel");
            return;
        };
        // An icon with neither a name nor pixels resets the toplevel to its default icon,
        // exactly like a null icon.
        let icon = icon
            .and_then(|icon| icon.data::<IconUserData>())
            .map(|data| data.lock().freeze())
            .filter(|icon| !icon.is_empty());
        with_states(&surface, |states| {
            *states.cached_state.get::<ToplevelIconCachedState>().pending() = ToplevelIconCachedState { icon };
        });
        if let Some(window) = self.window_for_surface(&surface) {
            with_decoration(&window, |deco| deco.icon_dirty = true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(edge: u32) -> Arc<Image> {
        Arc::new(Image::new(edge, edge))
    }

    #[test]
    fn a_buffer_of_the_same_size_and_scale_replaces_the_previous_one() {
        let mut icon = Icon::default();
        assert!(icon.is_empty());
        icon.add(32, 1, image(32));
        icon.add(32, 2, image(32));
        icon.add(64, 1, image(64));
        assert_eq!(icon.images().len(), 3, "size and scale together identify a buffer");
        let replacement = image(32);
        icon.add(32, 1, replacement.clone());
        assert_eq!(icon.images().len(), 3);
        assert!(Arc::ptr_eq(&icon.images()[0].1, &replacement));
        assert!(!icon.is_empty());
    }

    #[test]
    fn an_icon_is_immutable_once_frozen() {
        let mut builder = IconBuilder::default();
        builder.icon.name = Some("firefox".to_owned());
        assert!(!builder.is_frozen());
        let first = builder.freeze();
        assert!(builder.is_frozen());
        // Every toplevel the icon is set on shares the same snapshot.
        assert!(Arc::ptr_eq(&first, &builder.freeze()));
        assert_eq!(first.name.as_deref(), Some("firefox"));
    }

    #[test]
    fn a_nameless_icon_without_buffers_is_empty() {
        assert!(Icon::default().is_empty());
        let named = Icon {
            name: Some("kitty".to_owned()),
            buffers: Vec::new(),
        };
        assert!(!named.is_empty());
    }
}
