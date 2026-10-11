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
//! # Double buffering
//!
//! The image description set on a surface lives in smithay's cached surface state
//! ([`ColorCachedState`]): `set_image_description` / `unset_image_description` write the
//! *pending* state, `wl_surface.commit` snapshots it, and smithay applies the snapshot to the
//! *current* state when the transaction it belongs to applies: after the buffer's acquire
//! point (and any other blocker) is met, and, for synchronized subsurfaces, together with the
//! parent's commit. `CompositorHandler::commit` runs at that point, which is when
//! [`ColorManagementState::commit_surface`] copies the current state into the per-surface
//! [`ColorSurfaceState::current`] the renderer reads.
//!
//! # What is supported
//!
//! Parametric image descriptions (see [`params`] for the exact rules): the named
//! transfer functions sRGB, extended sRGB, gamma 2.2/2.8, BT.1886, extended linear, PQ and
//! HLG, power curves, the named primaries sRGB, BT.2020, DCI-P3, Display-P3, Adobe RGB and
//! CIE XYZ, custom chromaticities, luminances, mastering display metadata and CLL/FALL.
//! Render intents perceptual and relative (both handled as relative colorimetric by the
//! pipeline), and Windows scRGB (`create_windows_scrgb`: [`ImageDescription::WINDOWS_SCRGB`],
//! ready at once and, as the protocol says, without `get_information`). ICC profiles are
//! rejected with `unsupported_feature`.
//!
//! Image descriptions get identity numbers from a table of distinct descriptions
//! ([`IdentityTable`]); the table holds at most [`MAX_IDENTITIES`] entries, beyond which new
//! descriptions fail with `unsupported`.

mod dispatch;
pub mod params;
#[cfg(test)]
mod scrgb_tests;

use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU32, Ordering},
        Mutex, MutexGuard,
    },
};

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
            backend::GlobalId, protocol::wl_surface::WlSurface, Client, Dispatch, DisplayHandle, GlobalDispatch,
            Resource, Weak,
        },
    },
    utils::IsAlive,
    wayland::compositor::{with_states, Cacheable, SurfaceData},
};
use tracing::{debug, trace, warn};

use self::params::ParamsBuilder;
use super::{ImageDescription, OutputColorState};

/// Version of `wp_color_manager_v1` advertised to clients.
pub const VERSION: u32 = 1;

/// Render intents advertised with `supported_intent`.
pub const SUPPORTED_INTENTS: [RenderIntent; 2] = [RenderIntent::Perceptual, RenderIntent::Relative];

/// Features advertised with `supported_feature`.
pub const SUPPORTED_FEATURES: [Feature; 7] = [
    Feature::Parametric,
    Feature::SetPrimaries,
    Feature::SetTfPower,
    Feature::SetLuminances,
    Feature::SetMasteringDisplayPrimaries,
    Feature::ExtendedTargetVolume,
    Feature::WindowsScrgb,
];

/// Most distinct image descriptions that get an identity number; further new descriptions
/// fail with `unsupported`.
pub const MAX_IDENTITIES: usize = 4096;

/// Global state of the colour management protocol.
#[derive(Debug)]
pub struct ColorManagementState {
    global: GlobalId,
    /// Identity numbers of the distinct image descriptions seen so far.
    identities: IdentityTable,
    /// Live `wp_color_management_output_v1` objects (pruned lazily).
    outputs: Vec<WpColorManagementOutputV1>,
    /// Live `wp_color_management_surface_feedback_v1` objects (pruned lazily).
    feedbacks: Vec<WpColorManagementSurfaceFeedbackV1>,
    /// `wp_image_description_info_v1` objects waiting for their events.
    ///
    /// The information is deliberately not sent from the request handler that creates the
    /// object: the last of those events is `done`, which is a *destructor* event, so sending
    /// it there destroys an object the Wayland backend is still about to attach data to,
    /// which panics inside the backend. It is sent from the event loop instead, once the
    /// request has been dispatched ([`ColorManagementState::flush_information`]).
    pending_information: Vec<(WpImageDescriptionInfoV1, ImageDescription)>,
}

/// Compositor callbacks required by the protocol implementation.
pub trait ColorManagementHandler {
    /// Access to the protocol state.
    fn color_management_state(&mut self) -> &mut ColorManagementState;

    /// The current colour state of `output` (SDR when unknown).
    fn output_color_state(&self, output: &Output) -> OutputColorState;

    /// The output a surface is preferably shown on (its primary scanout output), if any.
    ///
    /// `None` also happens transiently (an occluded surface has no primary scanout output);
    /// the protocol keeps reporting the last known output's description in that case.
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

/// The identity a feedback object's client last learned about (through `preferred_changed`
/// or `get_preferred`), so that `preferred_changed` is only sent when the preferred
/// description really differs from what the client already knows.
#[derive(Debug, Default)]
pub struct PreferredTracker(AtomicU32);

impl PreferredTracker {
    /// Records `identity` as known to the client; `true` when it differs from the previous
    /// one (or nothing was known yet).
    pub fn update(&self, identity: u32) -> bool {
        self.0.swap(identity, Ordering::AcqRel) != identity
    }

    /// The identity last recorded (0 when none).
    pub fn last(&self) -> u32 {
        self.0.load(Ordering::Acquire)
    }
}

/// User data of a `wp_color_management_surface_feedback_v1` object.
#[derive(Debug)]
pub struct FeedbackUserData {
    /// The surface; a dead surface makes the object inert.
    pub surface: Weak<WlSurface>,
    /// The preferred identity the client last learned about.
    pub preferred: PreferredTracker,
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

/// Double-buffered colour management state of a `wl_surface`, kept in the surface's
/// `cached_state` so that it is applied exactly when the rest of the commit is.
#[derive(Clone, Copy, Debug, Default)]
pub struct ColorCachedState {
    /// The image description set with `set_image_description` (`None` after an unset, or
    /// when none was ever set).
    pub description: Option<ImageDescription>,
}

impl Cacheable for ColorCachedState {
    fn commit(&mut self, _dh: &DisplayHandle) -> Self {
        *self
    }

    fn merge_into(self, into: &mut Self, _dh: &DisplayHandle) {
        *into = self;
    }
}

/// Per-`wl_surface` colour management bookkeeping, stored in the surface's `data_map` behind
/// a [`Mutex`] ([`ColorSurfaceUserData`]).
#[derive(Debug, Default)]
pub struct ColorSurfaceState {
    /// The committed description (`None` = no description, treated as sRGB SDR); a copy of
    /// the applied [`ColorCachedState`] taken by [`ColorManagementState::commit_surface`].
    pub current: Option<ImageDescription>,
    /// Feedback objects created for this surface.
    pub feedbacks: Vec<WpColorManagementSurfaceFeedbackV1>,
    /// The output the surface was last known to be shown on and that output's description,
    /// reported as the preferred description while the surface has no primary scanout output
    /// (occluded, between frames).
    pub preferred: Option<(WeakOutput, ImageDescription)>,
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

/// Bit-exact key of an [`ImageDescription`] (every `f32` by its bits), so descriptions can
/// be looked up in a hash map.
#[derive(Clone, Debug, Hash, PartialEq, Eq)]
struct IdentityKey {
    /// Variant tag and, for power curves, the exponent bits.
    transfer: (u8, u32),
    primaries: [u32; 8],
    luminance: [u32; 3],
    mastering: Option<([u32; 8], u32, u32)>,
    max_cll: Option<u32>,
    max_fall: Option<u32>,
}

impl IdentityKey {
    fn of(d: &ImageDescription) -> Self {
        use super::TransferFunction as Tf;
        let primaries = |p: &super::Primaries| {
            [
                p.red.x.to_bits(),
                p.red.y.to_bits(),
                p.green.x.to_bits(),
                p.green.y.to_bits(),
                p.blue.x.to_bits(),
                p.blue.y.to_bits(),
                p.white.x.to_bits(),
                p.white.y.to_bits(),
            ]
        };
        let transfer = match d.transfer {
            Tf::Srgb => (0, 0),
            Tf::ExtSrgb => (1, 0),
            Tf::Gamma22 => (2, 0),
            Tf::Gamma28 => (3, 0),
            Tf::Bt1886 => (4, 0),
            Tf::ExtLinear => (5, 0),
            Tf::Pq => (6, 0),
            Tf::Hlg => (7, 0),
            Tf::Power(p) => (8, p.to_bits()),
        };
        IdentityKey {
            transfer,
            primaries: primaries(&d.primaries),
            luminance: [
                d.luminance.min.to_bits(),
                d.luminance.max.to_bits(),
                d.luminance.reference_white.to_bits(),
            ],
            mastering: d
                .mastering
                .as_ref()
                .map(|m| (primaries(&m.primaries), m.min_luminance.to_bits(), m.max_luminance.to_bits())),
            max_cll: d.max_cll.map(f32::to_bits),
            max_fall: d.max_fall.map(f32::to_bits),
        }
    }
}

/// Identity numbers of image descriptions: non-zero, unique, allocated in increasing order
/// and equal for bit-identical descriptions. Bounded by [`MAX_IDENTITIES`].
#[derive(Debug, Default)]
pub struct IdentityTable {
    identities: HashMap<IdentityKey, u32>,
    /// The identity allocated last (0 before the first one).
    last: u32,
}

impl IdentityTable {
    /// The identity of `description`, allocating a new one for a description not seen before.
    /// `None` when the table is full.
    pub fn identity(&mut self, description: &ImageDescription) -> Option<u32> {
        let key = IdentityKey::of(description);
        if let Some(identity) = self.identities.get(&key) {
            return Some(*identity);
        }
        if self.identities.len() >= MAX_IDENTITIES {
            return None;
        }
        let identity = self.last.checked_add(1)?;
        self.last = identity;
        self.identities.insert(key, identity);
        trace!(identity, "new image description {description}");
        Some(identity)
    }

    /// Number of distinct descriptions in the table.
    #[cfg(test)]
    fn len(&self) -> usize {
        self.identities.len()
    }
}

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

/// Sets the pending (double-buffered) image description of `surface`; it takes effect with
/// the surface's next commit.
pub(crate) fn set_pending_description(surface: &WlSurface, description: Option<ImageDescription>) {
    with_states(surface, |states| {
        states.cached_state.get::<ColorCachedState>().pending().description = description;
    });
}

/// Upgrades a weak surface handle, only when the surface is still alive.
pub(crate) fn live_surface(weak: &Weak<WlSurface>) -> Option<WlSurface> {
    weak.upgrade().ok().filter(IsAlive::alive)
}

/// The preferred description given what is known right now (`known`: the surface's current
/// preferred output and that output's description) and what was remembered from before.
///
/// A known output is remembered; without one the remembered description is reported (the
/// surface is merely occluded or between frames), and sRGB SDR only when no live output was
/// ever known.
fn resolve_preferred(
    remembered: &mut Option<(WeakOutput, ImageDescription)>,
    known: Option<(&Output, ImageDescription)>,
) -> ImageDescription {
    match known {
        Some((output, description)) => {
            *remembered = Some((output.downgrade(), description));
            description
        }
        None => match remembered {
            Some((output, description)) if output.upgrade().is_some() => *description,
            _ => {
                *remembered = None;
                ImageDescription::SDR_SRGB
            }
        },
    }
}

/// The description the compositor would prefer `surface` to use: the description of its
/// preferred output (or of the output it was last shown on while it has none), or sRGB SDR
/// when it was never shown anywhere.
pub fn preferred_description<D: ColorManagementHandler>(state: &D, surface: &WlSurface) -> ImageDescription {
    // `preferred_output` locks the surface itself: resolve it before taking our own lock.
    let known = state.preferred_output(surface).map(|output| {
        let description = state.output_color_state(&output).description;
        (output, description)
    });
    with_surface_state(surface, |surface_state| {
        resolve_preferred(
            &mut surface_state.preferred,
            known.as_ref().map(|(output, description)| (output, *description)),
        )
    })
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
            identities: IdentityTable::default(),
            outputs: Vec::new(),
            feedbacks: Vec::new(),
            pending_information: Vec::new(),
        }
    }

    /// The `wp_color_manager_v1` global.
    pub fn global(&self) -> GlobalId {
        self.global.clone()
    }

    /// The identity number of `description` (non-zero, stable, equal for equal descriptions),
    /// or `None` when [`MAX_IDENTITIES`] distinct descriptions exist already.
    pub fn identity(&mut self, description: &ImageDescription) -> Option<u32> {
        self.identities.identity(description)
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
    pub fn surface_description_in(states: &SurfaceData) -> Option<ImageDescription> {
        states
            .data_map
            .get::<ColorSurfaceUserData>()
            .and_then(|state| lock_recover(state).current)
    }

    /// Picks up the image description smithay just applied to `surface`'s current cached
    /// state. Called from the compositor's commit handler (which smithay invokes when the
    /// surface's transaction applies) after `on_commit_buffer_handler`. Returns `true` when
    /// the committed description changed.
    pub fn commit_surface(surface: &WlSurface) -> bool {
        with_states(surface, |states| {
            if !states.cached_state.has::<ColorCachedState>() {
                // No wp_color_management_surface_v1 request ever touched this surface.
                return false;
            }
            let committed = states.cached_state.get::<ColorCachedState>().current().description;
            let state = states.data_map.get_or_insert(ColorSurfaceUserData::default);
            let mut state = lock_recover(state);
            let changed = state.current != committed;
            if changed {
                match &committed {
                    Some(description) => debug!(surface = %surface.id(), "image description: {description}"),
                    None => debug!(surface = %surface.id(), "image description unset"),
                }
                state.current = committed;
            }
            changed
        })
    }

    /// Notifies the protocol that `output`'s colour state changed: every output object of
    /// `output` gets `image_description_changed`, then each of their clients gets one
    /// `wl_output.done` per `wl_output`, and feedback objects of surfaces shown on `output`
    /// (or last shown there, while occluded) get `preferred_changed` if the identity differs
    /// from what they know.
    pub fn output_changed<D: ColorManagementHandler>(state: &mut D, output: &Output, color_state: &OutputColorState) {
        let identity = state.color_management_state().identity(&color_state.description);
        if identity.is_none() {
            warn!(
                output = output.name(),
                "no identity for the output's image description (table full); feedback objects are not notified"
            );
        }
        let this = state.color_management_state();
        this.prune();
        // Pass 1: every output object of this output, whatever the client.
        let mut clients: Vec<Client> = Vec::new();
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
                if !clients.iter().any(|c| c.id() == client.id()) {
                    clients.push(client);
                }
            }
        }
        // Pass 2: one wl_output.done per wl_output per client, after all its objects' events.
        for client in clients {
            for wl_output in output.client_outputs(&client) {
                if wl_output.version() >= 2 {
                    wl_output.done();
                }
            }
        }

        let feedbacks = this.feedbacks.clone();
        for feedback in feedbacks {
            let Some(data) = feedback.data::<FeedbackUserData>() else {
                continue;
            };
            let Some(surface) = live_surface(&data.surface) else {
                continue;
            };
            let on_output = match state.preferred_output(&surface) {
                Some(preferred) => &preferred == output,
                None => with_surface_state(&surface, |s| {
                    s.preferred
                        .as_ref()
                        .is_some_and(|(last, _)| last.upgrade().as_ref() == Some(output))
                }),
            };
            if !on_output {
                continue;
            }
            with_surface_state(&surface, |s| {
                s.preferred = Some((output.downgrade(), color_state.description));
            });
            if let Some(identity) = identity {
                if data.preferred.update(identity) {
                    feedback.preferred_changed(identity);
                }
            }
        }
    }

    /// Notifies the protocol that a surface's preferred output changed: its feedback objects
    /// get `preferred_changed` with the identity of the new preferred description, unless
    /// that is the identity they already know.
    pub fn surface_output_changed<D: ColorManagementHandler>(state: &mut D, surface: &WlSurface) {
        if !surface.alive() {
            return;
        }
        let description = preferred_description(state, surface);
        let Some(identity) = state.color_management_state().identity(&description) else {
            warn!(surface = %surface.id(), "no identity for the preferred description (table full)");
            return;
        };
        with_surface_state(surface, |surface_state| {
            surface_state.feedbacks.retain(Resource::is_alive);
            for feedback in &surface_state.feedbacks {
                let changed = feedback
                    .data::<FeedbackUserData>()
                    .is_some_and(|data| data.preferred.update(identity));
                if changed {
                    feedback.preferred_changed(identity);
                }
            }
        });
    }

    /// Drops dead output and feedback objects from the tracking lists.
    fn prune(&mut self) {
        self.outputs.retain(Resource::is_alive);
        self.feedbacks.retain(Resource::is_alive);
    }

    /// Registers a new output object.
    /// Queues the events describing `description` on `info`; see
    /// [`ColorManagementState::pending_information`].
    pub(crate) fn queue_information(&mut self, info: WpImageDescriptionInfoV1, description: ImageDescription) {
        self.pending_information.push((info, description));
    }

    /// Sends the queued `wp_image_description_info_v1` events. Called once per event loop
    /// iteration, outside the request dispatch that created the objects.
    pub fn flush_information(&mut self) {
        for (info, description) in self.pending_information.drain(..) {
            if info.is_alive() {
                dispatch::send_information(&info, &description);
            }
        }
    }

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::{Luminance, MasteringDisplay, Primaries, TransferFunction};
    use smithay::output::{PhysicalProperties, Subpixel};

    fn output(name: &str) -> Output {
        Output::new(
            name.to_string(),
            PhysicalProperties {
                size: (600, 340).into(),
                subpixel: Subpixel::Unknown,
                make: "test".into(),
                model: name.into(),
                serial_number: String::new(),
            },
        )
    }

    fn description(max: f32) -> ImageDescription {
        let mut d = ImageDescription::SDR_SRGB;
        d.luminance.max = max;
        d
    }

    #[test]
    fn identities_are_unique_monotonic_and_stable() {
        let mut table = IdentityTable::default();
        assert_eq!(table.len(), 0);
        let srgb = table.identity(&ImageDescription::SDR_SRGB);
        let pq = table.identity(&ImageDescription::HDR_PQ_BT2020);
        assert_eq!(srgb, Some(1));
        assert_eq!(pq, Some(2));
        // Equal descriptions share an identity; the table does not grow.
        assert_eq!(table.identity(&ImageDescription::SDR_SRGB), srgb);
        assert_eq!(table.identity(&ImageDescription::HDR_PQ_BT2020), pq);
        assert_eq!(table.len(), 2);
        // Any field difference is a new identity, allocated in increasing order.
        let mut previous = 2;
        let variants = [
            ImageDescription {
                transfer: TransferFunction::Power(2.2),
                ..ImageDescription::SDR_SRGB
            },
            ImageDescription {
                transfer: TransferFunction::Power(2.4),
                ..ImageDescription::SDR_SRGB
            },
            ImageDescription {
                primaries: Primaries::DISPLAY_P3,
                ..ImageDescription::SDR_SRGB
            },
            description(81.0),
            ImageDescription {
                mastering: Some(MasteringDisplay {
                    primaries: Primaries::SRGB,
                    min_luminance: 0.2,
                    max_luminance: 80.0,
                }),
                ..ImageDescription::SDR_SRGB
            },
            ImageDescription {
                max_cll: Some(80.0),
                ..ImageDescription::SDR_SRGB
            },
            ImageDescription {
                max_fall: Some(80.0),
                ..ImageDescription::SDR_SRGB
            },
        ];
        for variant in &variants {
            let id = table.identity(variant).expect("room in the table");
            assert_eq!(id, previous + 1, "{variant}");
            previous = id;
            assert_eq!(table.identity(variant), Some(id));
        }
        assert_eq!(table.len(), 2 + variants.len());
        // Bit-exact: -0.0 and 0.0 are different keys, and NaN equals itself.
        let mut zero = ImageDescription::SDR_SRGB;
        zero.luminance.min = 0.0;
        let mut neg_zero = ImageDescription::SDR_SRGB;
        neg_zero.luminance.min = -0.0;
        assert_ne!(table.identity(&zero), table.identity(&neg_zero));
        let mut nan = ImageDescription::SDR_SRGB;
        nan.luminance.min = f32::NAN;
        assert_eq!(table.identity(&nan), table.identity(&nan));
    }

    #[test]
    fn identity_table_is_capped() {
        let mut table = IdentityTable::default();
        for i in 0..MAX_IDENTITIES {
            let id = table.identity(&description(100.0 + i as f32));
            assert_eq!(id, Some(i as u32 + 1));
        }
        assert_eq!(table.len(), MAX_IDENTITIES);
        // Known descriptions still resolve; a new one is refused.
        assert_eq!(table.identity(&description(100.0)), Some(1));
        assert_eq!(table.identity(&description(MAX_IDENTITIES as f32 + 99.0)), Some(MAX_IDENTITIES as u32));
        assert_eq!(table.identity(&ImageDescription::HDR_PQ_BT2020), None);
        assert_eq!(table.len(), MAX_IDENTITIES);
    }

    #[test]
    fn preferred_tracker_reports_changes_only() {
        let tracker = PreferredTracker::default();
        assert_eq!(tracker.last(), 0);
        assert!(tracker.update(3));
        assert!(!tracker.update(3));
        assert_eq!(tracker.last(), 3);
        assert!(tracker.update(5));
        assert!(tracker.update(3));
        assert!(!tracker.update(3));
    }

    #[test]
    fn preferred_description_survives_occlusion() {
        let out = output("DP-1");
        let hdr = ImageDescription::HDR_PQ_BT2020;
        let mut remembered = None;
        // Never shown anywhere: sRGB SDR.
        assert_eq!(resolve_preferred(&mut remembered, None), ImageDescription::SDR_SRGB);
        assert!(remembered.is_none());
        // Shown on an HDR output: that output's description, and it is remembered.
        assert_eq!(resolve_preferred(&mut remembered, Some((&out, hdr))), hdr);
        assert!(remembered.is_some());
        // Occluded (no primary scanout output): still the remembered description, not SDR.
        assert_eq!(resolve_preferred(&mut remembered, None), hdr);
        assert_eq!(resolve_preferred(&mut remembered, None), hdr);
        // Moved to another output: that one wins and is remembered in turn.
        let other = output("HDMI-A-1");
        let sdr = ImageDescription::SDR_SRGB;
        assert_eq!(resolve_preferred(&mut remembered, Some((&other, sdr))), sdr);
        assert_eq!(resolve_preferred(&mut remembered, None), sdr);
        assert!(remembered.as_ref().is_some_and(|(o, _)| o.upgrade().as_ref() == Some(&other)));
        // The remembered output going away means it is unknown again.
        drop(other);
        assert_eq!(resolve_preferred(&mut remembered, None), ImageDescription::SDR_SRGB);
        assert!(remembered.is_none());
    }

    #[test]
    fn cached_state_commit_snapshots_and_merge_overwrites() {
        let display = smithay::reexports::wayland_server::Display::<()>::new().expect("a display");
        let dh = display.handle();
        let mut pending = ColorCachedState::default();
        let mut current = ColorCachedState::default();
        assert_eq!(pending.description, None);
        // Nothing set: committing keeps the current state at "no description".
        Cacheable::commit(&mut pending, &dh).merge_into(&mut current, &dh);
        assert_eq!(current.description, None);
        // set_image_description writes the pending state; commit snapshots it (the pending
        // state persists, like every double-buffered surface state) and merging overwrites.
        let set = Some(description(Luminance::BT1886.max));
        pending.description = set;
        let snapshot = Cacheable::commit(&mut pending, &dh);
        assert_eq!(snapshot.description, set);
        assert_eq!(pending.description, set);
        snapshot.merge_into(&mut current, &dh);
        assert_eq!(current.description, set);
        // A commit without a new request keeps the description.
        Cacheable::commit(&mut pending, &dh).merge_into(&mut current, &dh);
        assert_eq!(current.description, set);
        // unset_image_description writes None; the next commit applies it.
        pending.description = None;
        assert_eq!(current.description, set);
        Cacheable::commit(&mut pending, &dh).merge_into(&mut current, &dh);
        assert_eq!(current.description, None);
    }
}
