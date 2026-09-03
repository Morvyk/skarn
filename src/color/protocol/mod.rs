//! `wp_color_management_v1` server implementation (protocol version 1).
//!
//! Clients describe how their buffers are encoded (`wp_image_description_v1`) and attach a
//! description to a surface (double-buffered, applied on commit). Outputs expose their
//! current encoding and surfaces get `preferred_changed` when the output they are shown on
//! changes between SDR and HDR.
//!
//! # Integration
//!
//! * Implement [`ColorManagementHandler`] for the compositor state and invoke
//!   [`crate::delegate_color_management!`] on it.
//! * Create the global with [`ColorManagementState::new`].
//! * Call [`ColorManagementState::commit_surface`] from the compositor's `commit` handler
//!   (after `on_commit_buffer_handler`); it returns `true` when the surface's committed
//!   description changed.
//! * Read a surface's committed description with [`ColorManagementState::surface_description`]
//!   when building render elements.
//! * Call [`ColorManagementState::output_changed`] after an output switched between SDR and
//!   HDR, and [`ColorManagementState::surface_output_changed`] when a surface's primary
//!   scanout output changed.
//!
//! # What is supported
//!
//! Parametric image descriptions only (see [`params`] for the exact rules): the named
//! transfer functions sRGB, extended sRGB, gamma 2.2/2.8, BT.1886, extended linear, PQ and
//! HLG, power curves, the named primaries sRGB, BT.2020, DCI-P3, Display-P3, Adobe RGB and
//! CIE XYZ, custom chromaticities, luminances, mastering display metadata and CLL/FALL.
//! Render intents perceptual and relative (both handled as relative colorimetric by the
//! pipeline). ICC profiles and Windows scRGB are rejected with `unsupported_feature`.
//!
//! # Limitations
//!
//! The pending image description is applied on every `wl_surface.commit` of the surface it
//! belongs to; for synchronized subsurfaces it is not deferred to the parent's commit.

mod dispatch;
pub mod params;

use std::sync::{Mutex, MutexGuard};

use smithay::{
    output::{Output, WeakOutput},
    reexports::{
        wayland_protocols::wp::color_management::v1::server::{
            wp_color_management_output_v1::WpColorManagementOutputV1,
            wp_color_management_surface_feedback_v1::WpColorManagementSurfaceFeedbackV1,
            wp_color_management_surface_v1::WpColorManagementSurfaceV1,
            wp_color_manager_v1::{Feature, RenderIntent, WpColorManagerV1},
            wp_image_description_creator_params_v1::WpImageDescriptionCreatorParamsV1,
            wp_image_description_info_v1::WpImageDescriptionInfoV1,
            wp_image_description_v1::WpImageDescriptionV1,
        },
        wayland_server::{
            backend::GlobalId, protocol::wl_surface::WlSurface, Dispatch, DisplayHandle, GlobalDispatch, Resource, Weak,
        },
    },
    utils::IsAlive,
    wayland::compositor::with_states,
};
use tracing::{debug, trace};

use self::params::ParamsBuilder;
use super::{ImageDescription, OutputColorState};

/// Version of `wp_color_manager_v1` advertised to clients.
pub const VERSION: u32 = 1;

/// Render intents advertised with `supported_intent`.
pub const SUPPORTED_INTENTS: [RenderIntent; 2] = [RenderIntent::Perceptual, RenderIntent::Relative];

/// Features advertised with `supported_feature`.
pub const SUPPORTED_FEATURES: [Feature; 6] = [
    Feature::Parametric,
    Feature::SetPrimaries,
    Feature::SetTfPower,
    Feature::SetLuminances,
    Feature::SetMasteringDisplayPrimaries,
    Feature::ExtendedTargetVolume,
];

/// Global state of the colour management protocol.
#[derive(Debug)]
pub struct ColorManagementState {
    global: GlobalId,
    /// Distinct image descriptions seen so far; the identity of `identities[i]` is `i + 1`.
    identities: Vec<ImageDescription>,
    /// Live `wp_color_management_output_v1` objects (pruned lazily).
    outputs: Vec<WpColorManagementOutputV1>,
    /// Live `wp_color_management_surface_feedback_v1` objects (pruned lazily).
    feedbacks: Vec<WpColorManagementSurfaceFeedbackV1>,
}

/// Compositor callbacks required by the protocol implementation.
pub trait ColorManagementHandler {
    /// Access to the protocol state.
    fn color_management_state(&mut self) -> &mut ColorManagementState;

    /// The current colour state of `output` (SDR when unknown).
    fn output_color_state(&self, output: &Output) -> OutputColorState;

    /// The output a surface is preferably shown on (its primary scanout output), if any.
    fn preferred_output(&self, surface: &WlSurface) -> Option<Output>;

    /// Called when a surface's committed image description changed (a repaint is needed and
    /// direct-scanout eligibility may have changed).
    fn surface_color_changed(&mut self, surface: &WlSurface) {
        let _ = surface;
    }
}

/// All the `Dispatch` / `GlobalDispatch` impls the compositor state needs for this protocol
/// (provided by [`crate::delegate_color_management!`]).
pub trait ColorManagementDispatch:
    GlobalDispatch<WpColorManagerV1, ()>
    + Dispatch<WpColorManagerV1, ()>
    + Dispatch<WpColorManagementOutputV1, OutputUserData>
    + Dispatch<WpColorManagementSurfaceV1, SurfaceUserData>
    + Dispatch<WpColorManagementSurfaceFeedbackV1, FeedbackUserData>
    + Dispatch<WpImageDescriptionCreatorParamsV1, CreatorParamsUserData>
    + Dispatch<WpImageDescriptionV1, ImageDescriptionUserData>
    + Dispatch<WpImageDescriptionInfoV1, ()>
    + 'static
{
}

impl<D> ColorManagementDispatch for D where
    D: GlobalDispatch<WpColorManagerV1, ()>
        + Dispatch<WpColorManagerV1, ()>
        + Dispatch<WpColorManagementOutputV1, OutputUserData>
        + Dispatch<WpColorManagementSurfaceV1, SurfaceUserData>
        + Dispatch<WpColorManagementSurfaceFeedbackV1, FeedbackUserData>
        + Dispatch<WpImageDescriptionCreatorParamsV1, CreatorParamsUserData>
        + Dispatch<WpImageDescriptionV1, ImageDescriptionUserData>
        + Dispatch<WpImageDescriptionInfoV1, ()>
        + 'static
{
}

/// User data of a `wp_color_management_output_v1` object.
#[derive(Debug)]
pub struct OutputUserData {
    /// The output; `None` (or dead) makes the object inert.
    pub output: Option<WeakOutput>,
}

impl OutputUserData {
    /// The output this object describes, if it still exists.
    pub fn output(&self) -> Option<Output> {
        self.output.as_ref().and_then(WeakOutput::upgrade)
    }
}

/// User data of a `wp_color_management_surface_v1` object.
#[derive(Debug)]
pub struct SurfaceUserData {
    /// The surface; a dead surface makes the object inert.
    pub surface: Weak<WlSurface>,
}

/// User data of a `wp_color_management_surface_feedback_v1` object.
#[derive(Debug)]
pub struct FeedbackUserData {
    /// The surface; a dead surface makes the object inert.
    pub surface: Weak<WlSurface>,
}

/// User data of a `wp_image_description_creator_params_v1` object: the parameters set so far.
#[derive(Debug, Default)]
pub struct CreatorParamsUserData {
    /// Accumulated parameters (`None` once `create` consumed them).
    pub params: Mutex<Option<ParamsBuilder>>,
}

/// User data of a `wp_image_description_v1` object; immutable after creation.
#[derive(Debug)]
pub struct ImageDescriptionUserData {
    /// The description; `None` when the object failed (it is never ready).
    pub description: Option<ImageDescription>,
    /// Identity sent with `ready` (0 for failed objects).
    pub identity: u32,
    /// Whether `get_information` is allowed on this object.
    pub information: bool,
}

/// Per-`wl_surface` colour management state, stored in the surface's `data_map` behind a
/// [`Mutex`] ([`ColorSurfaceUserData`]).
#[derive(Debug, Default)]
pub struct ColorSurfaceState {
    /// Double-buffered description set since the last commit (`Some(None)` = unset).
    pub pending: Option<Option<ImageDescription>>,
    /// The committed description (`None` = no description, treated as sRGB SDR).
    pub current: Option<ImageDescription>,
    /// Feedback objects created for this surface.
    pub feedbacks: Vec<WpColorManagementSurfaceFeedbackV1>,
    /// The (single) `wp_color_management_surface_v1` object, if it exists.
    surface_object: Option<Weak<WpColorManagementSurfaceV1>>,
}

impl ColorSurfaceState {
    /// Whether a live `wp_color_management_surface_v1` object exists for the surface.
    pub fn has_surface_object(&self) -> bool {
        self.surface_object.as_ref().is_some_and(|w| w.upgrade().is_ok())
    }
}

/// Type stored in the `wl_surface` data map.
pub type ColorSurfaceUserData = Mutex<ColorSurfaceState>;

/// Locks a mutex, recovering from poisoning (the state is plain data; a panic elsewhere
/// cannot leave it inconsistent in a way that matters).
pub(crate) fn lock_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Runs `f` on the colour state of `surface`, creating it if needed.
pub fn with_surface_state<T>(surface: &WlSurface, f: impl FnOnce(&mut ColorSurfaceState) -> T) -> T {
    with_states(surface, |states| {
        let state = states.data_map.get_or_insert(ColorSurfaceUserData::default);
        f(&mut lock_recover(state))
    })
}

/// Upgrades a weak surface handle, only when the surface is still alive.
pub(crate) fn live_surface(weak: &Weak<WlSurface>) -> Option<WlSurface> {
    weak.upgrade().ok().filter(IsAlive::alive)
}

/// The description the compositor would prefer `surface` to use: the description of its
/// preferred output, or sRGB SDR when it is not shown anywhere.
pub fn preferred_description<D: ColorManagementHandler>(state: &D, surface: &WlSurface) -> ImageDescription {
    state
        .preferred_output(surface)
        .map(|output| state.output_color_state(&output).description)
        .unwrap_or(ImageDescription::SDR_SRGB)
}

impl ColorManagementState {
    /// Creates the `wp_color_manager_v1` global (version [`VERSION`]).
    pub fn new<D>(display: &DisplayHandle) -> Self
    where
        D: ColorManagementHandler + ColorManagementDispatch + 'static,
    {
        let global = display.create_global::<D, WpColorManagerV1, ()>(VERSION, ());
        ColorManagementState {
            global,
            identities: Vec::new(),
            outputs: Vec::new(),
            feedbacks: Vec::new(),
        }
    }

    /// The `wp_color_manager_v1` global.
    pub fn global(&self) -> GlobalId {
        self.global.clone()
    }

    /// The identity number of `description` (non-zero, stable, equal for equal descriptions).
    pub fn identity(&mut self, description: &ImageDescription) -> u32 {
        let index = match self.identities.iter().position(|d| d == description) {
            Some(index) => index,
            None => {
                self.identities.push(*description);
                trace!(identity = self.identities.len(), "new image description {description}");
                self.identities.len() - 1
            }
        };
        (index as u32).saturating_add(1)
    }

    /// The committed image description of `surface`, if the client set one.
    ///
    /// Surfaces without one are sRGB SDR ([`ImageDescription::SDR_SRGB`]).
    pub fn surface_description(surface: &WlSurface) -> Option<ImageDescription> {
        if !surface.alive() {
            return None;
        }
        with_states(surface, Self::surface_description_in)
    }

    /// The committed image description read from a surface's `SurfaceData`.
    ///
    /// Use this from inside `with_states` / `with_surfaces` / `with_surface_tree_*` closures:
    /// they already hold the surface's lock, and calling [`Self::surface_description`] there
    /// would re-lock it and deadlock the compositor.
    pub fn surface_description_in(states: &smithay::wayland::compositor::SurfaceData) -> Option<ImageDescription> {
        states
            .data_map
            .get::<ColorSurfaceUserData>()
            .and_then(|state| lock_recover(state).current)
    }

    /// Applies the pending (double-buffered) image description of `surface`. Called from the
    /// compositor's commit handler after `on_commit_buffer_handler`. Returns `true` when the
    /// committed description changed.
    pub fn commit_surface(surface: &WlSurface) -> bool {
        with_states(surface, |states| {
            let Some(state) = states.data_map.get::<ColorSurfaceUserData>() else {
                return false;
            };
            let mut state = lock_recover(state);
            let Some(pending) = state.pending.take() else {
                return false;
            };
            let changed = state.current != pending;
            if changed {
                match &pending {
                    Some(description) => debug!(surface = %surface.id(), "image description: {description}"),
                    None => debug!(surface = %surface.id(), "image description unset"),
                }
            }
            state.current = pending;
            changed
        })
    }

    /// Notifies the protocol that `output`'s colour state changed: its output objects get
    /// `image_description_changed` (followed by `wl_output.done`), and feedback objects of
    /// surfaces whose preferred output is `output` get `preferred_changed`.
    pub fn output_changed<D: ColorManagementHandler>(state: &mut D, output: &Output, color_state: &OutputColorState) {
        let identity = state.color_management_state().identity(&color_state.description);
        let this = state.color_management_state();
        this.prune();
        let mut notified_clients = Vec::new();
        for object in &this.outputs {
            let same_output = object
                .data::<OutputUserData>()
                .and_then(OutputUserData::output)
                .is_some_and(|o| &o == output);
            if !same_output {
                continue;
            }
            object.image_description_changed();
            if let Some(client) = object.client() {
                if !notified_clients.contains(&client.id()) {
                    notified_clients.push(client.id());
                    for wl_output in output.client_outputs(&client) {
                        if wl_output.version() >= 2 {
                            wl_output.done();
                        }
                    }
                }
            }
        }

        let feedbacks = this.feedbacks.clone();
        for feedback in feedbacks {
            let Some(surface) = feedback
                .data::<FeedbackUserData>()
                .and_then(|d| live_surface(&d.surface))
            else {
                continue;
            };
            if state.preferred_output(&surface).as_ref() == Some(output) {
                feedback.preferred_changed(identity);
            }
        }
    }

    /// Notifies the protocol that a surface's preferred output changed: its feedback objects
    /// get `preferred_changed` with the identity of the new preferred description.
    pub fn surface_output_changed<D: ColorManagementHandler>(state: &mut D, surface: &WlSurface) {
        if !surface.alive() {
            return;
        }
        let description = preferred_description(state, surface);
        let identity = state.color_management_state().identity(&description);
        with_surface_state(surface, |surface_state| {
            surface_state.feedbacks.retain(Resource::is_alive);
            for feedback in &surface_state.feedbacks {
                feedback.preferred_changed(identity);
            }
        });
    }

    /// Drops dead output and feedback objects from the tracking lists.
    fn prune(&mut self) {
        self.outputs.retain(Resource::is_alive);
        self.feedbacks.retain(Resource::is_alive);
    }

    /// Registers a new output object.
    pub(crate) fn add_output(&mut self, object: WpColorManagementOutputV1) {
        self.prune();
        self.outputs.push(object);
    }

    /// Forgets an output object.
    pub(crate) fn remove_output(&mut self, object: &WpColorManagementOutputV1) {
        self.outputs.retain(|o| o.is_alive() && o != object);
    }

    /// Registers a new feedback object.
    pub(crate) fn add_feedback(&mut self, object: WpColorManagementSurfaceFeedbackV1) {
        self.prune();
        self.feedbacks.push(object);
    }

    /// Forgets a feedback object.
    pub(crate) fn remove_feedback(&mut self, object: &WpColorManagementSurfaceFeedbackV1) {
        self.feedbacks.retain(|f| f.is_alive() && f != object);
    }
}

/// Delegates the protocol dispatch to [`ColorManagementState`].
#[macro_export]
macro_rules! delegate_color_management {
    ($(@<$( $lt:tt $( : $clt:tt $(+ $dlt:tt )* )? ),+>)? $ty: ty) => {
        $crate::__delegate_color_management_dispatch!(
            $(@< $( $lt $( : $clt $(+ $dlt )* )? ),+ >)? $ty:
            $crate::color::protocol::ColorManagementState
        );
    };
}

/// Implementation detail of [`delegate_color_management!`].
#[doc(hidden)]
#[macro_export]
macro_rules! __delegate_color_management_dispatch {
    ($(@<$( $lt:tt $( : $clt:tt $(+ $dlt:tt )* )? ),+>)? $ty: ty: $state: ty) => {
        ::smithay::reexports::wayland_server::delegate_global_dispatch!($(@< $( $lt $( : $clt $(+ $dlt )* )? ),+ >)? $ty: [
            ::smithay::reexports::wayland_protocols::wp::color_management::v1::server::wp_color_manager_v1::WpColorManagerV1: ()
        ] => $state);
        ::smithay::reexports::wayland_server::delegate_dispatch!($(@< $( $lt $( : $clt $(+ $dlt )* )? ),+ >)? $ty: [
            ::smithay::reexports::wayland_protocols::wp::color_management::v1::server::wp_color_manager_v1::WpColorManagerV1: ()
        ] => $state);
        ::smithay::reexports::wayland_server::delegate_dispatch!($(@< $( $lt $( : $clt $(+ $dlt )* )? ),+ >)? $ty: [
            ::smithay::reexports::wayland_protocols::wp::color_management::v1::server::wp_color_management_output_v1::WpColorManagementOutputV1: $crate::color::protocol::OutputUserData
        ] => $state);
        ::smithay::reexports::wayland_server::delegate_dispatch!($(@< $( $lt $( : $clt $(+ $dlt )* )? ),+ >)? $ty: [
            ::smithay::reexports::wayland_protocols::wp::color_management::v1::server::wp_color_management_surface_v1::WpColorManagementSurfaceV1: $crate::color::protocol::SurfaceUserData
        ] => $state);
        ::smithay::reexports::wayland_server::delegate_dispatch!($(@< $( $lt $( : $clt $(+ $dlt )* )? ),+ >)? $ty: [
            ::smithay::reexports::wayland_protocols::wp::color_management::v1::server::wp_color_management_surface_feedback_v1::WpColorManagementSurfaceFeedbackV1: $crate::color::protocol::FeedbackUserData
        ] => $state);
        ::smithay::reexports::wayland_server::delegate_dispatch!($(@< $( $lt $( : $clt $(+ $dlt )* )? ),+ >)? $ty: [
            ::smithay::reexports::wayland_protocols::wp::color_management::v1::server::wp_image_description_creator_params_v1::WpImageDescriptionCreatorParamsV1: $crate::color::protocol::CreatorParamsUserData
        ] => $state);
        ::smithay::reexports::wayland_server::delegate_dispatch!($(@< $( $lt $( : $clt $(+ $dlt )* )? ),+ >)? $ty: [
            ::smithay::reexports::wayland_protocols::wp::color_management::v1::server::wp_image_description_v1::WpImageDescriptionV1: $crate::color::protocol::ImageDescriptionUserData
        ] => $state);
        ::smithay::reexports::wayland_server::delegate_dispatch!($(@< $( $lt $( : $clt $(+ $dlt )* )? ),+ >)? $ty: [
            ::smithay::reexports::wayland_protocols::wp::color_management::v1::server::wp_image_description_info_v1::WpImageDescriptionInfoV1: ()
        ] => $state);
    };
}
