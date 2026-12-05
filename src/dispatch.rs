//! The `Dispatch` of Smithay's protocols, one macro per protocol as Smithay had them.
//!
//! Smithay implements its protocols as `Dispatch2`/`GlobalDispatch2` on their user data and
//! offers one blanket `delegate_dispatch2!`, which implements `Dispatch<I, U>` for every user data
//! `U` that has a `Dispatch2<I, _>`. That blanket cannot sit next to Skarn's own `Dispatch` impls
//! whose user data is Smithay's or `()`: the selection hooks ([`crate::selection::persist`]) and
//! the virtual keyboard gate ([`crate::synthetic::virtual_keyboard`]) dispatch Smithay's user data
//! themselves, around Smithay's. So each protocol is forwarded here interface by interface, and a
//! state (Skarn, or a test's) names the protocols it serves.

/// `Dispatch<I, U> for $state` by `U`'s `Dispatch2<I, $state>`, for each `I: U`.
macro_rules! forward_dispatch {
    ($state:ty: [$($iface:ty : $data:ty),* $(,)?]) => {
        $(
            impl ::smithay::reexports::wayland_server::Dispatch<$iface, $data> for $state {
                fn request(
                    state: &mut Self,
                    client: &::smithay::reexports::wayland_server::Client,
                    resource: &$iface,
                    request: <$iface as ::smithay::reexports::wayland_server::Resource>::Request,
                    data: &$data,
                    dhandle: &::smithay::reexports::wayland_server::DisplayHandle,
                    data_init: &mut ::smithay::reexports::wayland_server::DataInit<'_, Self>,
                ) {
                    <$data as ::smithay::wayland::Dispatch2<$iface, $state>>::request(
                        data, state, client, resource, request, dhandle, data_init,
                    );
                }

                fn destroyed(
                    state: &mut Self,
                    client: ::smithay::reexports::wayland_server::backend::ClientId,
                    resource: &$iface,
                    data: &$data,
                ) {
                    <$data as ::smithay::wayland::Dispatch2<$iface, $state>>::destroyed(data, state, client, resource);
                }
            }
        )*
    };
}

/// `GlobalDispatch<I, U> for $state` by `U`'s `GlobalDispatch2<I, $state>`, for each `I: U`.
macro_rules! forward_global_dispatch {
    ($state:ty: [$($iface:ty : $data:ty),* $(,)?]) => {
        $(
            impl ::smithay::reexports::wayland_server::GlobalDispatch<$iface, $data> for $state {
                fn bind(
                    state: &mut Self,
                    dhandle: &::smithay::reexports::wayland_server::DisplayHandle,
                    client: &::smithay::reexports::wayland_server::Client,
                    resource: ::smithay::reexports::wayland_server::New<$iface>,
                    data: &$data,
                    data_init: &mut ::smithay::reexports::wayland_server::DataInit<'_, Self>,
                ) {
                    <$data as ::smithay::wayland::GlobalDispatch2<$iface, $state>>::bind(
                        data, state, dhandle, client, resource, data_init,
                    );
                }

                fn can_view(client: ::smithay::reexports::wayland_server::Client, data: &$data) -> bool {
                    <$data as ::smithay::wayland::GlobalDispatch2<$iface, $state>>::can_view(data, &client)
                }
            }
        )*
    };
}

macro_rules! delegate_compositor {
    ($state:ty) => {
        const _: () = {
            use ::smithay::reexports::wayland_server::protocol::{
                wl_callback::WlCallback, wl_compositor::WlCompositor, wl_region::WlRegion,
                wl_subcompositor::WlSubcompositor, wl_subsurface::WlSubsurface, wl_surface::WlSurface,
            };
            use ::smithay::wayland::{compositor as c, GlobalData};
            $crate::dispatch::forward_global_dispatch!($state: [WlCompositor: GlobalData, WlSubcompositor: GlobalData]);
            $crate::dispatch::forward_dispatch!($state: [
                WlCompositor: GlobalData,
                WlSubcompositor: GlobalData,
                WlCallback: GlobalData,
                WlSurface: c::SurfaceUserData,
                WlRegion: c::RegionUserData,
                WlSubsurface: c::SubsurfaceUserData,
            ]);
        };
    };
}

macro_rules! delegate_shm {
    ($state:ty) => {
        const _: () = {
            use ::smithay::reexports::wayland_server::protocol::{wl_buffer::WlBuffer, wl_shm::WlShm, wl_shm_pool::WlShmPool};
            use ::smithay::wayland::{shm, GlobalData};
            $crate::dispatch::forward_global_dispatch!($state: [WlShm: GlobalData]);
            $crate::dispatch::forward_dispatch!($state: [
                WlShm: GlobalData,
                WlShmPool: shm::ShmPoolUserData,
                WlBuffer: shm::ShmBufferUserData,
            ]);
        };
    };
}

macro_rules! delegate_single_pixel_buffer {
    ($state:ty) => {
        const _: () = {
            use ::smithay::reexports::wayland_protocols::wp::single_pixel_buffer::v1::server::wp_single_pixel_buffer_manager_v1::WpSinglePixelBufferManagerV1;
            use ::smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer;
            use ::smithay::wayland::{single_pixel_buffer as spb, GlobalData};
            $crate::dispatch::forward_global_dispatch!($state: [WpSinglePixelBufferManagerV1: GlobalData]);
            $crate::dispatch::forward_dispatch!($state: [
                WpSinglePixelBufferManagerV1: GlobalData,
                WlBuffer: spb::SinglePixelBufferUserData,
            ]);
        };
    };
}

macro_rules! delegate_dmabuf {
    ($state:ty) => {
        const _: () = {
            use ::smithay::reexports::wayland_protocols::wp::linux_dmabuf::zv1::server::{
                zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1, zwp_linux_dmabuf_feedback_v1::ZwpLinuxDmabufFeedbackV1,
                zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
            };
            use ::smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer;
            use ::smithay::wayland::dmabuf as d;
            $crate::dispatch::forward_global_dispatch!($state: [ZwpLinuxDmabufV1: d::DmabufGlobalData]);
            $crate::dispatch::forward_dispatch!($state: [
                ZwpLinuxDmabufV1: d::DmabufData,
                ZwpLinuxBufferParamsV1: d::DmabufParamsData,
                ZwpLinuxDmabufFeedbackV1: d::DmabufFeedbackData,
                WlBuffer: ::smithay::backend::allocator::dmabuf::Dmabuf,
            ]);
        };
    };
}

macro_rules! delegate_drm_syncobj {
    ($state:ty) => {
        const _: () = {
            use ::smithay::reexports::wayland_protocols::wp::linux_drm_syncobj::v1::server::{
                wp_linux_drm_syncobj_manager_v1::WpLinuxDrmSyncobjManagerV1,
                wp_linux_drm_syncobj_surface_v1::WpLinuxDrmSyncobjSurfaceV1,
                wp_linux_drm_syncobj_timeline_v1::WpLinuxDrmSyncobjTimelineV1,
            };
            use ::smithay::wayland::{drm_syncobj as s, GlobalData};
            $crate::dispatch::forward_global_dispatch!($state: [WpLinuxDrmSyncobjManagerV1: s::DrmSyncobjGlobalData]);
            $crate::dispatch::forward_dispatch!($state: [
                WpLinuxDrmSyncobjManagerV1: GlobalData,
                WpLinuxDrmSyncobjSurfaceV1: s::DrmSyncobjSurfaceData,
                WpLinuxDrmSyncobjTimelineV1: s::DrmSyncobjTimelineData,
            ]);
        };
    };
}

macro_rules! delegate_drm_lease {
    ($state:ty) => {
        const _: () = {
            use ::smithay::reexports::wayland_protocols::wp::drm_lease::v1::server::{
                wp_drm_lease_connector_v1::WpDrmLeaseConnectorV1, wp_drm_lease_device_v1::WpDrmLeaseDeviceV1,
                wp_drm_lease_request_v1::WpDrmLeaseRequestV1, wp_drm_lease_v1::WpDrmLeaseV1,
            };
            use ::smithay::wayland::drm_lease as l;
            $crate::dispatch::forward_global_dispatch!($state: [WpDrmLeaseDeviceV1: l::DrmLeaseDeviceGlobalData]);
            $crate::dispatch::forward_dispatch!($state: [
                WpDrmLeaseDeviceV1: l::DrmLeaseDeviceData,
                WpDrmLeaseConnectorV1: l::DrmLeaseConnectorData,
                WpDrmLeaseRequestV1: l::DrmLeaseRequestData,
                WpDrmLeaseV1: l::DrmLeaseData,
            ]);
        };
    };
}

macro_rules! delegate_seat {
    ($state:ty) => {
        const _: () = {
            use ::smithay::reexports::wayland_server::protocol::{
                wl_keyboard::WlKeyboard, wl_pointer::WlPointer, wl_seat::WlSeat, wl_touch::WlTouch,
            };
            use ::smithay::wayland::seat as s;
            $crate::dispatch::forward_global_dispatch!($state: [WlSeat: s::SeatGlobalData<$state>]);
            $crate::dispatch::forward_dispatch!($state: [
                WlSeat: s::SeatUserData<$state>,
                WlPointer: s::PointerUserData<$state>,
                WlKeyboard: s::KeyboardUserData<$state>,
                WlTouch: s::TouchUserData<$state>,
            ]);
        };
    };
}

macro_rules! delegate_relative_pointer {
    ($state:ty) => {
        const _: () = {
            use ::smithay::reexports::wayland_protocols::wp::relative_pointer::zv1::server::{
                zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1, zwp_relative_pointer_v1::ZwpRelativePointerV1,
            };
            use ::smithay::wayland::{relative_pointer as r, GlobalData};
            $crate::dispatch::forward_global_dispatch!($state: [ZwpRelativePointerManagerV1: GlobalData]);
            $crate::dispatch::forward_dispatch!($state: [
                ZwpRelativePointerManagerV1: GlobalData,
                ZwpRelativePointerV1: r::RelativePointerUserData<$state>,
            ]);
        };
    };
}

macro_rules! delegate_pointer_gestures {
    ($state:ty) => {
        const _: () = {
            use ::smithay::reexports::wayland_protocols::wp::pointer_gestures::zv1::server::{
                zwp_pointer_gesture_hold_v1::ZwpPointerGestureHoldV1, zwp_pointer_gesture_pinch_v1::ZwpPointerGesturePinchV1,
                zwp_pointer_gesture_swipe_v1::ZwpPointerGestureSwipeV1, zwp_pointer_gestures_v1::ZwpPointerGesturesV1,
            };
            use ::smithay::wayland::{pointer_gestures as g, GlobalData};
            $crate::dispatch::forward_global_dispatch!($state: [ZwpPointerGesturesV1: GlobalData]);
            $crate::dispatch::forward_dispatch!($state: [
                ZwpPointerGesturesV1: GlobalData,
                ZwpPointerGestureSwipeV1: g::PointerGestureUserData<$state>,
                ZwpPointerGesturePinchV1: g::PointerGestureUserData<$state>,
                ZwpPointerGestureHoldV1: g::PointerGestureUserData<$state>,
            ]);
        };
    };
}

macro_rules! delegate_cursor_shape {
    ($state:ty) => {
        const _: () = {
            use ::smithay::reexports::wayland_protocols::wp::cursor_shape::v1::server::{
                wp_cursor_shape_device_v1::WpCursorShapeDeviceV1, wp_cursor_shape_manager_v1::WpCursorShapeManagerV1,
            };
            use ::smithay::wayland::{cursor_shape as c, GlobalData};
            $crate::dispatch::forward_global_dispatch!($state: [WpCursorShapeManagerV1: GlobalData]);
            $crate::dispatch::forward_dispatch!($state: [
                WpCursorShapeManagerV1: GlobalData,
                WpCursorShapeDeviceV1: c::CursorShapeDeviceUserData<$state>,
            ]);
        };
    };
}

macro_rules! delegate_pointer_constraints {
    ($state:ty) => {
        const _: () = {
            use ::smithay::reexports::wayland_protocols::wp::pointer_constraints::zv1::server::{
                zwp_confined_pointer_v1::ZwpConfinedPointerV1, zwp_locked_pointer_v1::ZwpLockedPointerV1,
                zwp_pointer_constraints_v1::ZwpPointerConstraintsV1,
            };
            use ::smithay::wayland::{pointer_constraints as p, GlobalData};
            $crate::dispatch::forward_global_dispatch!($state: [ZwpPointerConstraintsV1: GlobalData]);
            $crate::dispatch::forward_dispatch!($state: [
                ZwpPointerConstraintsV1: GlobalData,
                ZwpConfinedPointerV1: p::PointerConstraintUserData<$state>,
                ZwpLockedPointerV1: p::PointerConstraintUserData<$state>,
            ]);
        };
    };
}

macro_rules! delegate_output {
    ($state:ty) => {
        const _: () = {
            use ::smithay::reexports::wayland_protocols::xdg::xdg_output::zv1::server::{
                zxdg_output_manager_v1::ZxdgOutputManagerV1, zxdg_output_v1::ZxdgOutputV1,
            };
            use ::smithay::reexports::wayland_server::protocol::wl_output::WlOutput;
            use ::smithay::wayland::{output as o, GlobalData};
            $crate::dispatch::forward_global_dispatch!($state: [WlOutput: o::WlOutputData, ZxdgOutputManagerV1: GlobalData]);
            $crate::dispatch::forward_dispatch!($state: [
                WlOutput: o::OutputUserData,
                ZxdgOutputManagerV1: GlobalData,
                ZxdgOutputV1: o::XdgOutputUserData,
            ]);
        };
    };
}

macro_rules! delegate_presentation {
    ($state:ty) => {
        const _: () = {
            use ::smithay::reexports::wayland_protocols::wp::presentation_time::server::{
                wp_presentation::WpPresentation, wp_presentation_feedback::WpPresentationFeedback,
            };
            use ::smithay::wayland::{presentation as p, GlobalData};
            $crate::dispatch::forward_global_dispatch!($state: [WpPresentation: p::PresentationData]);
            $crate::dispatch::forward_dispatch!($state: [
                WpPresentation: p::PresentationData,
                WpPresentationFeedback: GlobalData,
            ]);
        };
    };
}

macro_rules! delegate_viewporter {
    ($state:ty) => {
        const _: () = {
            use ::smithay::reexports::wayland_protocols::wp::viewporter::server::{
                wp_viewport::WpViewport, wp_viewporter::WpViewporter,
            };
            use ::smithay::wayland::{viewporter as v, GlobalData};
            $crate::dispatch::forward_global_dispatch!($state: [WpViewporter: GlobalData]);
            $crate::dispatch::forward_dispatch!($state: [WpViewporter: GlobalData, WpViewport: v::ViewportState]);
        };
    };
}

macro_rules! delegate_fifo {
    ($state:ty) => {
        const _: () = {
            use ::smithay::reexports::wayland_protocols::wp::fifo::v1::server::{
                wp_fifo_manager_v1::WpFifoManagerV1, wp_fifo_v1::WpFifoV1,
            };
            use ::smithay::wayland::fifo as f;
            $crate::dispatch::forward_global_dispatch!($state: [WpFifoManagerV1: f::FifoManagerData]);
            $crate::dispatch::forward_dispatch!($state: [WpFifoManagerV1: f::FifoManagerData, WpFifoV1: f::FifoData]);
        };
    };
}

macro_rules! delegate_commit_timing {
    ($state:ty) => {
        const _: () = {
            use ::smithay::reexports::wayland_protocols::wp::commit_timing::v1::server::{
                wp_commit_timer_v1::WpCommitTimerV1, wp_commit_timing_manager_v1::WpCommitTimingManagerV1,
            };
            use ::smithay::wayland::commit_timing as c;
            $crate::dispatch::forward_global_dispatch!($state: [WpCommitTimingManagerV1: c::CommitTimingManagerData]);
            $crate::dispatch::forward_dispatch!($state: [
                WpCommitTimingManagerV1: c::CommitTimingManagerData,
                WpCommitTimerV1: c::CommitTimerData,
            ]);
        };
    };
}

macro_rules! delegate_fractional_scale {
    ($state:ty) => {
        const _: () = {
            use ::smithay::reexports::wayland_protocols::wp::fractional_scale::v1::server::{
                wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1, wp_fractional_scale_v1::WpFractionalScaleV1,
            };
            use ::smithay::wayland::{fractional_scale as f, GlobalData};
            $crate::dispatch::forward_global_dispatch!($state: [WpFractionalScaleManagerV1: GlobalData]);
            $crate::dispatch::forward_dispatch!($state: [
                WpFractionalScaleManagerV1: GlobalData,
                WpFractionalScaleV1: f::FractionalScaleData,
            ]);
        };
    };
}

macro_rules! delegate_idle_notify {
    ($state:ty) => {
        const _: () = {
            use ::smithay::reexports::wayland_protocols::ext::idle_notify::v1::server::{
                ext_idle_notification_v1::ExtIdleNotificationV1, ext_idle_notifier_v1::ExtIdleNotifierV1,
            };
            use ::smithay::wayland::{idle_notify as i, GlobalData};
            $crate::dispatch::forward_global_dispatch!($state: [ExtIdleNotifierV1: GlobalData]);
            $crate::dispatch::forward_dispatch!($state: [
                ExtIdleNotifierV1: GlobalData,
                ExtIdleNotificationV1: i::IdleNotificationUserData,
            ]);
        };
    };
}

macro_rules! delegate_idle_inhibit {
    ($state:ty) => {
        const _: () = {
            use ::smithay::reexports::wayland_protocols::wp::idle_inhibit::zv1::server::{
                zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1, zwp_idle_inhibitor_v1::ZwpIdleInhibitorV1,
            };
            use ::smithay::wayland::{idle_inhibit as i, GlobalData};
            $crate::dispatch::forward_global_dispatch!($state: [ZwpIdleInhibitManagerV1: GlobalData]);
            $crate::dispatch::forward_dispatch!($state: [
                ZwpIdleInhibitManagerV1: GlobalData,
                ZwpIdleInhibitorV1: i::inhibitor::IdleInhibitorState,
            ]);
        };
    };
}

macro_rules! delegate_xdg_activation {
    ($state:ty) => {
        const _: () = {
            use ::smithay::reexports::wayland_protocols::xdg::activation::v1::server::{
                xdg_activation_token_v1::XdgActivationTokenV1, xdg_activation_v1::XdgActivationV1,
            };
            use ::smithay::wayland::{xdg_activation as a, GlobalData};
            $crate::dispatch::forward_global_dispatch!($state: [XdgActivationV1: GlobalData]);
            $crate::dispatch::forward_dispatch!($state: [
                XdgActivationV1: GlobalData,
                XdgActivationTokenV1: a::ActivationTokenData,
            ]);
        };
    };
}

macro_rules! delegate_session_lock {
    ($state:ty) => {
        const _: () = {
            use ::smithay::reexports::wayland_protocols::ext::session_lock::v1::server::{
                ext_session_lock_manager_v1::ExtSessionLockManagerV1, ext_session_lock_surface_v1::ExtSessionLockSurfaceV1,
                ext_session_lock_v1::ExtSessionLockV1,
            };
            use ::smithay::wayland::{session_lock as l, GlobalData};
            $crate::dispatch::forward_global_dispatch!($state: [ExtSessionLockManagerV1: l::SessionLockManagerGlobalData]);
            $crate::dispatch::forward_dispatch!($state: [
                ExtSessionLockManagerV1: GlobalData,
                ExtSessionLockV1: l::SessionLockState,
                ExtSessionLockSurfaceV1: l::ExtLockSurfaceUserData,
            ]);
        };
    };
}

macro_rules! delegate_keyboard_shortcuts_inhibit {
    ($state:ty) => {
        const _: () = {
            use ::smithay::reexports::wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::server::{
                zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1,
                zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1,
            };
            use ::smithay::wayland::{keyboard_shortcuts_inhibit as k, GlobalData};
            $crate::dispatch::forward_global_dispatch!($state: [ZwpKeyboardShortcutsInhibitManagerV1: GlobalData]);
            $crate::dispatch::forward_dispatch!($state: [
                ZwpKeyboardShortcutsInhibitManagerV1: GlobalData,
                ZwpKeyboardShortcutsInhibitorV1: k::KeyboardShortcutsInhibitorUserData,
            ]);
        };
    };
}

macro_rules! delegate_layer_shell {
    ($state:ty) => {
        const _: () = {
            use ::smithay::reexports::wayland_protocols_wlr::layer_shell::v1::server::{
                zwlr_layer_shell_v1::ZwlrLayerShellV1, zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
            };
            use ::smithay::wayland::{shell::wlr_layer as l, GlobalData};
            $crate::dispatch::forward_global_dispatch!($state: [ZwlrLayerShellV1: l::WlrLayerShellGlobalData]);
            $crate::dispatch::forward_dispatch!($state: [
                ZwlrLayerShellV1: GlobalData,
                ZwlrLayerSurfaceV1: l::WlrLayerSurfaceUserData,
            ]);
        };
    };
}

macro_rules! delegate_xdg_shell {
    ($state:ty) => {
        const _: () = {
            use ::smithay::reexports::wayland_protocols::xdg::shell::server::{
                xdg_popup::XdgPopup, xdg_positioner::XdgPositioner, xdg_surface::XdgSurface, xdg_toplevel::XdgToplevel,
                xdg_wm_base::XdgWmBase,
            };
            use ::smithay::wayland::{shell::xdg as x, GlobalData};
            $crate::dispatch::forward_global_dispatch!($state: [XdgWmBase: GlobalData]);
            $crate::dispatch::forward_dispatch!($state: [
                XdgWmBase: x::XdgWmBaseUserData,
                XdgPositioner: x::XdgPositionerUserData,
                XdgSurface: x::XdgSurfaceUserData,
                XdgToplevel: x::XdgShellSurfaceUserData,
                XdgPopup: x::XdgShellSurfaceUserData,
            ]);
        };
    };
}

macro_rules! delegate_xdg_decoration {
    ($state:ty) => {
        const _: () = {
            use ::smithay::reexports::wayland_protocols::xdg::decoration::zv1::server::{
                zxdg_decoration_manager_v1::ZxdgDecorationManagerV1, zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1,
            };
            use ::smithay::wayland::{shell::xdg as x, GlobalData};
            $crate::dispatch::forward_global_dispatch!($state: [ZxdgDecorationManagerV1: x::decoration::XdgDecorationManagerGlobalData]);
            $crate::dispatch::forward_dispatch!($state: [
                ZxdgDecorationManagerV1: GlobalData,
                ZxdgToplevelDecorationV1: x::ToplevelSurface,
            ]);
        };
    };
}

macro_rules! delegate_security_context {
    ($state:ty) => {
        const _: () = {
            use ::smithay::reexports::wayland_protocols::wp::security_context::v1::server::{
                wp_security_context_manager_v1::WpSecurityContextManagerV1, wp_security_context_v1::WpSecurityContextV1,
            };
            use ::smithay::wayland::{security_context as s, GlobalData};
            $crate::dispatch::forward_global_dispatch!($state: [WpSecurityContextManagerV1: s::SecurityContextGlobalData]);
            $crate::dispatch::forward_dispatch!($state: [
                WpSecurityContextManagerV1: GlobalData,
                WpSecurityContextV1: s::SecurityContextUserData,
            ]);
        };
    };
}

macro_rules! delegate_foreign_toplevel_list {
    ($state:ty) => {
        const _: () = {
            use ::smithay::reexports::wayland_protocols::ext::foreign_toplevel_list::v1::server::{
                ext_foreign_toplevel_handle_v1::ExtForeignToplevelHandleV1, ext_foreign_toplevel_list_v1::ExtForeignToplevelListV1,
            };
            use ::smithay::wayland::{foreign_toplevel_list as f, GlobalData};
            $crate::dispatch::forward_global_dispatch!($state: [ExtForeignToplevelListV1: f::ForeignToplevelListGlobalData]);
            $crate::dispatch::forward_dispatch!($state: [
                ExtForeignToplevelListV1: GlobalData,
                ExtForeignToplevelHandleV1: f::ForeignToplevelHandle,
            ]);
        };
    };
}

macro_rules! delegate_xwayland_shell {
    ($state:ty) => {
        const _: () = {
            use ::smithay::reexports::wayland_protocols::xwayland::shell::v1::server::{
                xwayland_shell_v1::XwaylandShellV1, xwayland_surface_v1::XwaylandSurfaceV1,
            };
            use ::smithay::wayland::{xwayland_shell as x, GlobalData};
            $crate::dispatch::forward_global_dispatch!($state: [XwaylandShellV1: GlobalData]);
            $crate::dispatch::forward_dispatch!($state: [
                XwaylandShellV1: GlobalData,
                XwaylandSurfaceV1: x::XWaylandSurfaceUserData,
            ]);
        };
    };
}

/// The managers of the four selection protocols; their devices and sources are the selection
/// hooks' ([`crate::selection::persist`]).
macro_rules! delegate_selection_managers {
    ($state:ty) => {
        const _: () = {
            use ::smithay::reexports::wayland_protocols::ext::data_control::v1::server::ext_data_control_manager_v1::ExtDataControlManagerV1;
            use ::smithay::reexports::wayland_protocols::wp::primary_selection::zv1::server::zwp_primary_selection_device_manager_v1::ZwpPrimarySelectionDeviceManagerV1;
            use ::smithay::reexports::wayland_protocols_wlr::data_control::v1::server::zwlr_data_control_manager_v1::ZwlrDataControlManagerV1;
            use ::smithay::reexports::wayland_server::protocol::wl_data_device_manager::WlDataDeviceManager;
            use ::smithay::wayland::{selection as s, GlobalData};
            $crate::dispatch::forward_global_dispatch!($state: [
                WlDataDeviceManager: GlobalData,
                ZwpPrimarySelectionDeviceManagerV1: s::primary_selection::PrimaryDeviceManagerGlobalData,
                ExtDataControlManagerV1: s::ext_data_control::ExtDataControlManagerGlobalData,
                ZwlrDataControlManagerV1: s::wlr_data_control::DataControlManagerGlobalData,
            ]);
            $crate::dispatch::forward_dispatch!($state: [
                WlDataDeviceManager: GlobalData,
                ZwpPrimarySelectionDeviceManagerV1: GlobalData,
                ExtDataControlManagerV1: s::ext_data_control::ExtDataControlManagerUserData,
                ZwlrDataControlManagerV1: s::wlr_data_control::DataControlManagerUserData,
            ]);
        };
    };
}

/// Smithay's data device whole, for test states without Skarn's selection hooks.
#[cfg(test)]
macro_rules! delegate_data_device {
    ($state:ty) => {
        const _: () = {
            use ::smithay::reexports::wayland_server::protocol::{
                wl_data_device::WlDataDevice, wl_data_device_manager::WlDataDeviceManager, wl_data_source::WlDataSource,
            };
            use ::smithay::wayland::{selection::data_device as d, GlobalData};
            $crate::dispatch::forward_global_dispatch!($state: [WlDataDeviceManager: GlobalData]);
            $crate::dispatch::forward_dispatch!($state: [
                WlDataDeviceManager: GlobalData,
                WlDataDevice: d::DataDeviceUserData,
                WlDataSource: d::DataSourceUserData,
            ]);
        };
    };
}

#[cfg(test)]
pub(crate) use delegate_data_device;
pub(crate) use {
    delegate_commit_timing, delegate_compositor, delegate_cursor_shape, delegate_dmabuf, delegate_drm_lease,
    delegate_drm_syncobj,
    delegate_fifo, delegate_foreign_toplevel_list, delegate_fractional_scale, delegate_idle_inhibit,
    delegate_idle_notify, delegate_keyboard_shortcuts_inhibit, delegate_layer_shell, delegate_output,
    delegate_pointer_constraints, delegate_pointer_gestures, delegate_presentation, delegate_relative_pointer, delegate_seat,
    delegate_security_context, delegate_selection_managers, delegate_session_lock, delegate_shm,
    delegate_single_pixel_buffer, delegate_viewporter, delegate_xdg_activation, delegate_xdg_decoration,
    delegate_xdg_shell, delegate_xwayland_shell, forward_dispatch, forward_global_dispatch,
};
