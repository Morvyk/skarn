//! `GlobalDispatch` / `Dispatch` implementations for every `wp_color_management_v1` object.
//!
//! All implementations are generic over the compositor state `D` and delegated to
//! [`ColorManagementState`] by [`crate::delegate_color_management!`].

use smithay::{
    output::Output,
    reexports::{
        wayland_protocols::wp::color_management::v1::server::{
            wp_color_management_output_v1::{self, WpColorManagementOutputV1},
            wp_color_management_surface_feedback_v1::{self, WpColorManagementSurfaceFeedbackV1},
            wp_color_management_surface_v1::{self, WpColorManagementSurfaceV1},
            wp_color_manager_v1::{self, WpColorManagerV1},
            wp_image_description_creator_params_v1::{self, WpImageDescriptionCreatorParamsV1},
            wp_image_description_info_v1::WpImageDescriptionInfoV1,
            wp_image_description_v1::{self, Cause, WpImageDescriptionV1},
        },
        wayland_server::{
            backend::ClientId, Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
        },
    },
};
use tracing::{debug, warn};

use super::{
    live_surface, lock_recover,
    params::{information, Created, ParamsBuilder, SUPPORTED_PRIMARIES, SUPPORTED_TFS},
    preferred_description, set_pending_description, with_surface_state, ColorManagementDispatch,
    ColorManagementHandler, ColorManagementState, CreatorParamsUserData, FeedbackUserData, ImageDescriptionUserData,
    OutputUserData, PreferredTracker, SurfaceUserData, MAX_IDENTITIES, SUPPORTED_FEATURES, SUPPORTED_INTENTS,
};
use crate::color::ImageDescription;

/// How a new `wp_image_description_v1` object comes to life.
enum Outcome {
    /// `ready(identity)` with this description.
    Ready(ImageDescription),
    /// `failed(cause, msg)`; the object can only be destroyed.
    Failed(Cause, String),
}

/// Initialises a new image description object and sends its `ready` or `failed` event.
///
/// A ready description that cannot get an identity (the identity table holds
/// [`MAX_IDENTITIES`] distinct descriptions already) fails with `unsupported` instead.
fn init_description<D>(
    state: &mut D,
    data_init: &mut DataInit<'_, D>,
    new: New<WpImageDescriptionV1>,
    outcome: Outcome,
    information: bool,
) -> WpImageDescriptionV1
where
    D: ColorManagementHandler + ColorManagementDispatch,
{
    let (cause, message) = match outcome {
        Outcome::Ready(description) => match state.color_management_state().identity(&description) {
            Some(identity) => {
                let object = data_init.init(
                    new,
                    ImageDescriptionUserData {
                        description: Some(description),
                        identity,
                        information,
                    },
                );
                object.ready(identity);
                return object;
            }
            None => (
                Cause::Unsupported,
                format!("too many distinct image descriptions (at most {MAX_IDENTITIES})"),
            ),
        },
        Outcome::Failed(cause, message) => (cause, message),
    };
    let object = data_init.init(
        new,
        ImageDescriptionUserData {
            description: None,
            identity: 0,
            information: false,
        },
    );
    debug!(?cause, "image description failed: {message}");
    object.failed(cause, message);
    object
}

/// Sends the `wp_image_description_info_v1` events describing `d`, then `done`.
///
/// `done` is a destructor event, so this must never run inside the request that created the
/// object: see [`ColorManagementState::pending_information`].
pub(super) fn send_information(info: &WpImageDescriptionInfoV1, d: &ImageDescription) {
    let values = information(d);
    let p = values.primaries;
    info.primaries(p[0], p[1], p[2], p[3], p[4], p[5], p[6], p[7]);
    if let Some(named) = values.primaries_named {
        info.primaries_named(named);
    }
    if let Some(named) = values.tf_named {
        info.tf_named(named);
    }
    if let Some(exponent) = values.tf_power {
        info.tf_power(exponent);
    }
    let (min, max, reference) = values.luminances;
    info.luminances(min, max, reference);
    let t = values.target_primaries;
    info.target_primaries(t[0], t[1], t[2], t[3], t[4], t[5], t[6], t[7]);
    let (target_min, target_max) = values.target_luminance;
    info.target_luminance(target_min, target_max);
    if let Some(max_cll) = values.target_max_cll {
        info.target_max_cll(max_cll);
    }
    if let Some(max_fall) = values.target_max_fall {
        info.target_max_fall(max_fall);
    }
    info.done();
}

/*
 * wp_color_manager_v1
 */

impl<D> GlobalDispatch<WpColorManagerV1, (), D> for ColorManagementState
where
    D: ColorManagementHandler + ColorManagementDispatch,
{
    fn bind(
        _state: &mut D,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<WpColorManagerV1>,
        _global_data: &(),
        data_init: &mut DataInit<'_, D>,
    ) {
        let manager = data_init.init(resource, ());
        for intent in SUPPORTED_INTENTS {
            manager.supported_intent(intent);
        }
        for feature in SUPPORTED_FEATURES {
            manager.supported_feature(feature);
        }
        for tf in SUPPORTED_TFS {
            manager.supported_tf_named(tf);
        }
        for primaries in SUPPORTED_PRIMARIES {
            manager.supported_primaries_named(primaries);
        }
        manager.done();
    }
}

impl<D> Dispatch<WpColorManagerV1, (), D> for ColorManagementState
where
    D: ColorManagementHandler + ColorManagementDispatch,
{
    fn request(
        state: &mut D,
        _client: &Client,
        resource: &WpColorManagerV1,
        request: wp_color_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        use wp_color_manager_v1::{Error, Request};
        match request {
            Request::Destroy => {}
            Request::GetOutput { id, output } => {
                let output = Output::from_resource(&output);
                if output.is_none() {
                    debug!("get_output for a removed wl_output; the object is inert");
                }
                let object = data_init.init(
                    id,
                    OutputUserData {
                        output: output.map(|o| o.downgrade()),
                    },
                );
                state.color_management_state().add_output(object);
            }
            Request::GetSurface { id, surface } => {
                let exists = with_surface_state(&surface, |s| s.has_surface_object());
                if exists {
                    resource.post_error(
                        Error::SurfaceExists,
                        "the surface already has a wp_color_management_surface_v1 object",
                    );
                    return;
                }
                let object = data_init.init(
                    id,
                    SurfaceUserData {
                        surface: surface.downgrade(),
                    },
                );
                with_surface_state(&surface, |s| s.surface_object = Some(object.downgrade()));
            }
            Request::GetSurfaceFeedback { id, surface } => {
                let object = data_init.init(
                    id,
                    FeedbackUserData {
                        surface: surface.downgrade(),
                        preferred: PreferredTracker::default(),
                    },
                );
                with_surface_state(&surface, |s| {
                    s.feedbacks.retain(Resource::is_alive);
                    s.feedbacks.push(object.clone());
                });
                state.color_management_state().add_feedback(object);
            }
            Request::CreateIccCreator { .. } => {
                resource.post_error(Error::UnsupportedFeature, "ICC image descriptions are not supported");
            }
            Request::CreateParametricCreator { obj } => {
                data_init.init(
                    obj,
                    CreatorParamsUserData {
                        params: std::sync::Mutex::new(Some(ParamsBuilder::new())),
                    },
                );
            }
            Request::CreateWindowsScrgb { image_description } => {
                // Pre-defined, so ready at once; the protocol does not allow `get_information`.
                init_description(
                    state,
                    data_init,
                    image_description,
                    Outcome::Ready(ImageDescription::WINDOWS_SCRGB),
                    false,
                );
            }
            // Version 2+ requests; the global is advertised at version 1.
            _ => {
                resource.post_error(Error::UnsupportedFeature, "request not available in version 1");
            }
        }
    }
}

/*
 * wp_color_management_output_v1
 */

impl<D> Dispatch<WpColorManagementOutputV1, OutputUserData, D> for ColorManagementState
where
    D: ColorManagementHandler + ColorManagementDispatch,
{
    fn request(
        state: &mut D,
        _client: &Client,
        _resource: &WpColorManagementOutputV1,
        request: wp_color_management_output_v1::Request,
        data: &OutputUserData,
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        use wp_color_management_output_v1::Request;
        match request {
            Request::Destroy => {}
            Request::GetImageDescription { image_description } => {
                let outcome = match data.output() {
                    Some(output) => Outcome::Ready(state.output_color_state(&output).description),
                    None => Outcome::Failed(Cause::NoOutput, "the output no longer exists".into()),
                };
                init_description(state, data_init, image_description, outcome, true);
            }
            _ => {}
        }
    }

    fn destroyed(state: &mut D, _client: ClientId, resource: &WpColorManagementOutputV1, _data: &OutputUserData) {
        state.color_management_state().remove_output(resource);
    }
}

/*
 * wp_color_management_surface_v1
 */

impl<D> Dispatch<WpColorManagementSurfaceV1, SurfaceUserData, D> for ColorManagementState
where
    D: ColorManagementHandler + ColorManagementDispatch,
{
    fn request(
        _state: &mut D,
        _client: &Client,
        resource: &WpColorManagementSurfaceV1,
        request: wp_color_management_surface_v1::Request,
        data: &SurfaceUserData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        use wp_color_management_surface_v1::{Error, Request};
        match request {
            Request::Destroy => {
                // The unset happens in `destroyed`, which also runs on client disconnect.
            }
            Request::SetImageDescription {
                image_description,
                render_intent,
            } => {
                let Some(surface) = live_surface(&data.surface) else {
                    resource.post_error(Error::Inert, "the wl_surface was destroyed");
                    return;
                };
                let description = image_description
                    .data::<ImageDescriptionUserData>()
                    .and_then(|d| d.description);
                let Some(description) = description else {
                    resource.post_error(Error::ImageDescription, "the image description is not ready");
                    return;
                };
                let supported = matches!(render_intent, WEnum::Value(intent) if SUPPORTED_INTENTS.contains(&intent));
                if !supported {
                    let intent = match render_intent {
                        WEnum::Value(intent) => intent as u32,
                        WEnum::Unknown(raw) => raw,
                    };
                    resource.post_error(Error::RenderIntent, format!("render intent {intent} is not supported"));
                    return;
                }
                // Double-buffered: applied with the surface's next commit.
                set_pending_description(&surface, Some(description));
            }
            Request::UnsetImageDescription => {
                let Some(surface) = live_surface(&data.surface) else {
                    resource.post_error(Error::Inert, "the wl_surface was destroyed");
                    return;
                };
                set_pending_description(&surface, None);
            }
            _ => {}
        }
    }

    fn destroyed(_state: &mut D, _client: ClientId, _resource: &WpColorManagementSurfaceV1, data: &SurfaceUserData) {
        // "Destroy the object and do the same as unset_image_description."
        if let Some(surface) = live_surface(&data.surface) {
            set_pending_description(&surface, None);
            with_surface_state(&surface, |s| s.surface_object = None);
        }
    }
}

/*
 * wp_color_management_surface_feedback_v1
 */

impl<D> Dispatch<WpColorManagementSurfaceFeedbackV1, FeedbackUserData, D> for ColorManagementState
where
    D: ColorManagementHandler + ColorManagementDispatch,
{
    fn request(
        state: &mut D,
        _client: &Client,
        resource: &WpColorManagementSurfaceFeedbackV1,
        request: wp_color_management_surface_feedback_v1::Request,
        data: &FeedbackUserData,
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        use wp_color_management_surface_feedback_v1::{Error, Request};
        match request {
            Request::Destroy => {}
            // Every description we produce is parametric, so both requests are the same.
            Request::GetPreferred { image_description } | Request::GetPreferredParametric { image_description } => {
                let Some(surface) = live_surface(&data.surface) else {
                    resource.post_error(Error::Inert, "the wl_surface was destroyed");
                    return;
                };
                let description = preferred_description(state, &surface);
                let object = init_description(state, data_init, image_description, Outcome::Ready(description), true);
                // The client now knows this identity: no `preferred_changed` until it differs.
                if let Some(identity) = object
                    .data::<ImageDescriptionUserData>()
                    .map(|d| d.identity)
                    .filter(|identity| *identity != 0)
                {
                    data.preferred.update(identity);
                }
            }
            _ => {}
        }
    }

    fn destroyed(
        state: &mut D,
        _client: ClientId,
        resource: &WpColorManagementSurfaceFeedbackV1,
        data: &FeedbackUserData,
    ) {
        state.color_management_state().remove_feedback(resource);
        if let Some(surface) = live_surface(&data.surface) {
            with_surface_state(&surface, |s| s.feedbacks.retain(|f| f.is_alive() && f != resource));
        }
    }
}

/*
 * wp_image_description_creator_params_v1
 */

impl<D> Dispatch<WpImageDescriptionCreatorParamsV1, CreatorParamsUserData, D> for ColorManagementState
where
    D: ColorManagementHandler + ColorManagementDispatch,
{
    fn request(
        state: &mut D,
        _client: &Client,
        resource: &WpImageDescriptionCreatorParamsV1,
        request: wp_image_description_creator_params_v1::Request,
        data: &CreatorParamsUserData,
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        use wp_image_description_creator_params_v1::{Error, Request};

        let mut guard = lock_recover(&data.params);
        let Some(builder) = guard.as_mut() else {
            // Cannot happen: `create` is a destructor, so no request follows it.
            warn!("request on a consumed wp_image_description_creator_params_v1");
            return;
        };

        let result = match request {
            Request::Create { image_description } => {
                let builder = guard.take().unwrap_or_default();
                match builder.create() {
                    Ok(Created::Ready(description)) => {
                        init_description(state, data_init, image_description, Outcome::Ready(description), false);
                    }
                    Ok(Created::Unsupported(message)) => {
                        init_description(
                            state,
                            data_init,
                            image_description,
                            Outcome::Failed(Cause::Unsupported, message),
                            false,
                        );
                    }
                    Err(err) => resource.post_error(err.code, err.message),
                }
                return;
            }
            Request::SetTfNamed { tf } => builder.set_tf_named(tf.into_result().ok()),
            Request::SetTfPower { eexp } => builder.set_tf_power(eexp),
            Request::SetPrimariesNamed { primaries } => builder.set_primaries_named(primaries.into_result().ok()),
            Request::SetPrimaries {
                r_x,
                r_y,
                g_x,
                g_y,
                b_x,
                b_y,
                w_x,
                w_y,
            } => builder.set_primaries([r_x, r_y, g_x, g_y, b_x, b_y, w_x, w_y]),
            Request::SetLuminances {
                min_lum,
                max_lum,
                reference_lum,
            } => builder.set_luminances(min_lum, max_lum, reference_lum),
            Request::SetMasteringDisplayPrimaries {
                r_x,
                r_y,
                g_x,
                g_y,
                b_x,
                b_y,
                w_x,
                w_y,
            } => builder.set_mastering_display_primaries([r_x, r_y, g_x, g_y, b_x, b_y, w_x, w_y]),
            Request::SetMasteringLuminance { min_lum, max_lum } => builder.set_mastering_luminance(min_lum, max_lum),
            Request::SetMaxCll { max_cll } => builder.set_max_cll(max_cll),
            Request::SetMaxFall { max_fall } => builder.set_max_fall(max_fall),
            _ => {
                resource.post_error(Error::UnsupportedFeature, "request not available in version 1");
                return;
            }
        };
        if let Err(err) = result {
            resource.post_error(err.code, err.message);
        }
    }
}

/*
 * wp_image_description_v1
 */

impl<D> Dispatch<WpImageDescriptionV1, ImageDescriptionUserData, D> for ColorManagementState
where
    D: ColorManagementHandler + ColorManagementDispatch,
{
    fn request(
        state: &mut D,
        _client: &Client,
        resource: &WpImageDescriptionV1,
        request: wp_image_description_v1::Request,
        data: &ImageDescriptionUserData,
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        use wp_image_description_v1::{Error, Request};
        match request {
            Request::Destroy => {}
            Request::GetInformation { information } => {
                let Some(description) = data.description.as_ref() else {
                    resource.post_error(Error::NotReady, "the image description is not ready");
                    return;
                };
                if !data.information {
                    resource.post_error(Error::NoInformation, "get_information is not allowed on this object");
                    return;
                }
                let info = data_init.init(information, ());
                // Queued, not sent: the last event is `done`, a destructor, and destroying
                // the object here would pull it out from under the Wayland backend, which is
                // still about to attach this object's data.
                let description = *description;
                state.color_management_state().queue_information(info, description);
            }
            _ => {}
        }
    }
}

/*
 * wp_image_description_info_v1 (events only)
 */

impl<D> Dispatch<WpImageDescriptionInfoV1, (), D> for ColorManagementState
where
    D: ColorManagementHandler + ColorManagementDispatch,
{
    fn request(
        _state: &mut D,
        _client: &Client,
        _resource: &WpImageDescriptionInfoV1,
        _request: <WpImageDescriptionInfoV1 as Resource>::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        // The interface has no requests.
    }
}
