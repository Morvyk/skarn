//! Both sides of `skarn_portal_v1` in one process, the way Skarn and xdg-desktop-portal-skarn use
//! them: a wayland-server display carrying the three portal-only globals, and wayland-client
//! connections over socket pairs, one of them standing in for the `WAYLAND_SOCKET` Skarn hands
//! to the portal.
//!
//! `every_message_round_trips` sends every request of every interface and has the compositor
//! answer with every event, so a message the scanner generates wrongly, an argument that does
//! not survive the wire (an fd, a nullable string, a bitfield, an enum of another interface, a
//! `new_id` of another protocol) or a global shown to the wrong client fails here rather than
//! in a live session. The compositor is a stub: what it answers is scripted, not Skarn's policy.

use std::io::{Read, Write};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::sync::Arc;

use skarn_protocols::portal::v1::client::{
    skarn_notifier_v1::SkarnNotifierV1, skarn_portal_manager_v1::SkarnPortalManagerV1,
    skarn_screenshot_manager_v1::SkarnScreenshotManagerV1,
};
use wayland_client::protocol::wl_registry::WlRegistry;
use wayland_client::{Connection, EventQueue};
use wayland_server::Display;

use compositor::{ClientRole, Compositor, Role, WINDOW};
use portal::Portal;

/// Skarn's side: wayland-server, the generated server code and the capture source type of
/// wayland-protocols (the one Smithay re-exports).
mod compositor {
    use std::os::unix::net::UnixStream;

    use skarn_protocols::portal::v1::server::{
        skarn_color_picker_v1::{self, SkarnColorPickerV1},
        skarn_notifier_v1::{self, SkarnNotifierV1},
        skarn_portal_dialog_v1::{self, SkarnPortalDialogV1},
        skarn_portal_manager_v1::{self, Capability, SkarnPortalManagerV1},
        skarn_screencast_picker_v1::{self, SkarnScreencastPickerV1},
        skarn_screenshot_manager_v1::{self, SkarnScreenshotManagerV1},
        skarn_shortcut_v1::{self, SkarnShortcutV1},
        skarn_shortcuts_dialog_v1::{self, Mode, SkarnShortcutsDialogV1},
    };
    use wayland_protocols::ext::image_capture_source::v1::server::ext_image_capture_source_v1::{
        self, ExtImageCaptureSourceV1,
    };
    use wayland_server::backend::ClientData;
    use wayland_server::{Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum};

    /// The role Skarn gives a client when it inserts it; only the portal sees the globals.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Role {
        Regular,
        Portal,
    }

    /// Stand-in for Skarn's `ClientState`.
    pub struct ClientRole(pub Role);

    impl ClientData for ClientRole {}

    fn is_portal(client: &Client) -> bool {
        client
            .get_data::<ClientRole>()
            .is_some_and(|data| data.0 == Role::Portal)
    }

    /// The one window the stub knows: identifier, client area width and height.
    pub const WINDOW: (&str, i32, i32) = ("f3a9c0de5b7a4e1f8d2c6b9a0e4f7d13", 1280, 800);

    /// A compositor that logs every request and answers from a script:
    ///
    /// * the manager's bind: every capability, two output identities (one without an EDID) and
    ///   an export batch that unsets `DISPLAY`;
    /// * a screencast picker: an output, [`WINDOW`] and all outputs, then `done`; a screenshot
    ///   picker: `cancelled(parent_closed)`;
    /// * a trigger with a modifier: `registered`, then two presses, the second without an
    ///   activation token; a bare key: `rejected(unsafe)`;
    /// * a bind dialog: both rows assigned, then `done`; a configure dialog:
    ///   `cancelled(unavailable)`;
    /// * a dialog client: `parent`, then at once `parent_closed`; its socket is kept;
    /// * `query_toplevel`: the size of [`WINDOW`], 0 × 0 for any other identifier;
    /// * a colour picker with a parent: `picked`; without one: `cancelled(unavailable)`;
    /// * the notifier's bind: two `notify` events, serials 1 and 2, the second with every
    ///   optional string empty; `sent` or `failed` for a serial other than those two is
    ///   `invalid_serial`.
    #[derive(Default)]
    pub struct Compositor {
        pub requests: Vec<String>,
        pub dialog_sockets: Vec<UnixStream>,
    }

    impl Compositor {
        pub fn create_globals(dh: &DisplayHandle) {
            dh.create_global::<Self, SkarnPortalManagerV1, ()>(1, ());
            dh.create_global::<Self, SkarnScreenshotManagerV1, ()>(1, ());
            dh.create_global::<Self, SkarnNotifierV1, ()>(1, ());
        }

        pub fn take_requests(&mut self) -> Vec<String> {
            std::mem::take(&mut self.requests)
        }
    }

    /// What a picker was created for: the same interface serves both.
    #[derive(Clone, Copy, Debug)]
    pub enum Purpose {
        Screencast,
        Screenshot,
    }

    impl Purpose {
        fn name(self) -> &'static str {
            match self {
                Purpose::Screencast => "screencast",
                Purpose::Screenshot => "screenshot",
            }
        }
    }

    /// Stand-in for Skarn's capture source data (`CaptureSource::AllOutputs`).
    pub struct AllOutputsSource;

    impl GlobalDispatch<SkarnPortalManagerV1, ()> for Compositor {
        fn bind(
            _state: &mut Self,
            _dh: &DisplayHandle,
            _client: &Client,
            resource: New<SkarnPortalManagerV1>,
            _: &(),
            data_init: &mut DataInit<'_, Self>,
        ) {
            let manager = data_init.init(resource, ());
            // The order the protocol promises: capabilities, the output identities, the first
            // export batch.
            manager.capabilities(Capability::all());
            manager.output_identity("DP-1".into(), "DEL".into(), "DELL U2723QE".into(), "7XK2F83".into());
            manager.output_identity("HDMI-A-1".into(), String::new(), String::new(), String::new());
            manager.export_environment("WAYLAND_DISPLAY".into(), "wayland-1".into());
            manager.export_environment("XDG_CURRENT_DESKTOP".into(), "skarn".into());
            manager.export_environment("XDG_SESSION_DESKTOP".into(), "skarn".into());
            manager.export_environment("XDG_SESSION_TYPE".into(), "wayland".into());
            manager.export_environment("DISPLAY".into(), String::new());
            manager.export_environment_done();
        }

        fn can_view(client: Client, _: &()) -> bool {
            is_portal(&client)
        }
    }

    impl Dispatch<SkarnPortalManagerV1, ()> for Compositor {
        fn request(
            state: &mut Self,
            _client: &Client,
            manager: &SkarnPortalManagerV1,
            request: skarn_portal_manager_v1::Request,
            _: &(),
            _dh: &DisplayHandle,
            data_init: &mut DataInit<'_, Self>,
        ) {
            use skarn_portal_manager_v1::Request;
            let line = match request {
                Request::Destroy => "destroy".to_string(),
                Request::Ready => "ready".to_string(),
                Request::CreateScreencastPicker { id } => {
                    data_init.init(id, Purpose::Screencast);
                    "create_screencast_picker".to_string()
                }
                Request::CreateAllOutputsSource { source } => {
                    // The one new_id of another protocol. It only compiles because the generated
                    // `New` names wayland-protocols' ExtImageCaptureSourceV1, the type Skarn's
                    // capture code initialises through Smithay's re-export.
                    data_init.init(source, AllOutputsSource);
                    "create_all_outputs_source".to_string()
                }
                Request::RegisterShortcut {
                    id,
                    app_id,
                    shortcut_id,
                    trigger,
                } => {
                    let grab = data_init.init(id, ());
                    if trigger.contains('+') {
                        grab.registered("Ctrl+Alt+r".into(), "Ctrl+Alt+R".into());
                        // The seconds do not fit in 32 bits, so both halves are exercised.
                        grab.activated(1, 2, 345_000_000, Some("skarn-activation-1".into()));
                        grab.deactivated(1, 2, 400_000_000);
                        grab.activated(1, 3, 0, None);
                        grab.deactivated(1, 3, 100_000_000);
                    } else {
                        grab.rejected(skarn_shortcut_v1::RejectReason::Unsafe);
                    }
                    format!("register_shortcut {app_id:?} {shortcut_id:?} {trigger:?}")
                }
                Request::CreateShortcutsDialog {
                    id,
                    app_id,
                    app_name,
                    parent_window,
                    mode,
                } => {
                    // As in Skarn, an unknown mode is handled as bind.
                    let known = match mode {
                        WEnum::Value(mode) => mode,
                        WEnum::Unknown(_) => Mode::Bind,
                    };
                    data_init.init(id, known);
                    format!("create_shortcuts_dialog {app_id:?} {app_name:?} {parent_window:?} {mode:?}")
                }
                Request::CreateDialogClient {
                    id,
                    socket,
                    parent_window,
                    flags,
                } => {
                    let dialog = data_init.init(id, ());
                    dialog.parent(1, "org.gnome.Loupe".into());
                    dialog.parent_closed();
                    state.dialog_sockets.push(UnixStream::from(socket));
                    format!("create_dialog_client {parent_window:?} {flags:?}")
                }
                Request::QueryToplevel { identifier } => {
                    let line = format!("query_toplevel {identifier:?}");
                    let (width, height) = if identifier == WINDOW.0 {
                        (WINDOW.1, WINDOW.2)
                    } else {
                        (0, 0)
                    };
                    manager.toplevel_info(identifier, width, height);
                    line
                }
                other => panic!("unexpected request {other:?}"),
            };
            state.requests.push(format!("manager.{line}"));
        }
    }

    impl GlobalDispatch<SkarnScreenshotManagerV1, ()> for Compositor {
        fn bind(
            _state: &mut Self,
            _dh: &DisplayHandle,
            _client: &Client,
            resource: New<SkarnScreenshotManagerV1>,
            _: &(),
            data_init: &mut DataInit<'_, Self>,
        ) {
            data_init.init(resource, ());
        }

        fn can_view(client: Client, _: &()) -> bool {
            is_portal(&client)
        }
    }

    impl Dispatch<SkarnScreenshotManagerV1, ()> for Compositor {
        fn request(
            state: &mut Self,
            _client: &Client,
            _manager: &SkarnScreenshotManagerV1,
            request: skarn_screenshot_manager_v1::Request,
            _: &(),
            _dh: &DisplayHandle,
            data_init: &mut DataInit<'_, Self>,
        ) {
            use skarn_screenshot_manager_v1::Request;
            let line = match request {
                Request::Destroy => "destroy".to_string(),
                Request::CreateScreenshotPicker { id } => {
                    data_init.init(id, Purpose::Screenshot);
                    "create_screenshot_picker".to_string()
                }
                Request::CreateColorPicker { id, parent_window } => {
                    let picker = data_init.init(id, ());
                    if parent_window.is_empty() {
                        picker.cancelled(skarn_color_picker_v1::CancelReason::Unavailable);
                    } else {
                        picker.picked("DP-1".into(), 10, 20);
                    }
                    format!("create_color_picker {parent_window:?}")
                }
                other => panic!("unexpected request {other:?}"),
            };
            state.requests.push(format!("screenshots.{line}"));
        }
    }

    impl GlobalDispatch<SkarnNotifierV1, ()> for Compositor {
        fn bind(
            _state: &mut Self,
            _dh: &DisplayHandle,
            _client: &Client,
            resource: New<SkarnNotifierV1>,
            _: &(),
            data_init: &mut DataInit<'_, Self>,
        ) {
            use skarn_notifier_v1::{Action, Urgency};
            let notifier = data_init.init(resource, ());
            notifier.notify(
                1,
                "Screenshot".into(),
                "applets-screenshooter".into(),
                "Screenshot saved".into(),
                "Saved as Screenshot_20260925_141503.png".into(),
                "/run/user/1000/skarn/screenshots/7.png".into(),
                "/mnt/HDD/Pictures/Screenshots/Screenshot_20260925_141503.png".into(),
                Action::Open | Action::ShowInFolder,
                Urgency::Normal,
                -1,
            );
            notifier.notify(
                2,
                "Screenshot".into(),
                String::new(),
                "Screenshot failed".into(),
                String::new(),
                String::new(),
                String::new(),
                Action::empty(),
                Urgency::Critical,
                0,
            );
        }

        fn can_view(client: Client, _: &()) -> bool {
            is_portal(&client)
        }
    }

    impl Dispatch<SkarnNotifierV1, ()> for Compositor {
        fn request(
            state: &mut Self,
            _client: &Client,
            notifier: &SkarnNotifierV1,
            request: skarn_notifier_v1::Request,
            _: &(),
            _dh: &DisplayHandle,
            _data_init: &mut DataInit<'_, Self>,
        ) {
            use skarn_notifier_v1::Request;
            let (serial, line) = match request {
                Request::Destroy => (None, "destroy".to_string()),
                Request::Sent { serial } => (Some(serial), format!("sent {serial}")),
                Request::Failed { serial, reason } => (Some(serial), format!("failed {serial} {reason:?}")),
                other => panic!("unexpected request {other:?}"),
            };
            if let Some(serial @ (0 | 3..)) = serial {
                notifier.post_error(
                    skarn_notifier_v1::Error::InvalidSerial,
                    format!("serial {serial} was never notified"),
                );
            }
            state.requests.push(format!("notifier.{line}"));
        }
    }

    impl Dispatch<SkarnScreencastPickerV1, Purpose> for Compositor {
        fn request(
            state: &mut Self,
            _client: &Client,
            picker: &SkarnScreencastPickerV1,
            request: skarn_screencast_picker_v1::Request,
            purpose: &Purpose,
            _dh: &DisplayHandle,
            _data_init: &mut DataInit<'_, Self>,
        ) {
            use skarn_screencast_picker_v1::{CancelReason, Request};
            let line = match request {
                Request::Destroy => "destroy".to_string(),
                Request::SetApp { app_id, app_name } => format!("set_app {app_id:?} {app_name:?}"),
                Request::SetParentWindow { parent_window } => format!("set_parent_window {parent_window:?}"),
                Request::SetSourceTypes { types } => format!("set_source_types {types:?}"),
                Request::SetMultiple { multiple } => format!("set_multiple {multiple}"),
                Request::SetCursorVisible { visible } => format!("set_cursor_visible {visible}"),
                Request::SetPersist { mode, remember } => format!("set_persist {mode:?} {remember}"),
                Request::PreselectOutput { name } => format!("preselect_output {name:?}"),
                Request::PreselectToplevel { identifier } => format!("preselect_toplevel {identifier:?}"),
                Request::PreselectAllOutputs => "preselect_all_outputs".to_string(),
                Request::Show => {
                    match purpose {
                        Purpose::Screencast => {
                            picker.selected_output("DP-1".into());
                            picker.selected_toplevel(WINDOW.0.into(), WINDOW.1, WINDOW.2);
                            picker.selected_all_outputs();
                            picker.done(1, 0);
                        }
                        Purpose::Screenshot => picker.cancelled(CancelReason::ParentClosed),
                    }
                    "show".to_string()
                }
                other => panic!("unexpected request {other:?}"),
            };
            state.requests.push(format!("{}.{line}", purpose.name()));
        }
    }

    impl Dispatch<SkarnShortcutV1, ()> for Compositor {
        fn request(
            state: &mut Self,
            _client: &Client,
            _grab: &SkarnShortcutV1,
            request: skarn_shortcut_v1::Request,
            _: &(),
            _dh: &DisplayHandle,
            _data_init: &mut DataInit<'_, Self>,
        ) {
            match request {
                skarn_shortcut_v1::Request::Destroy => state.requests.push("shortcut.destroy".into()),
                other => panic!("unexpected request {other:?}"),
            }
        }
    }

    impl Dispatch<SkarnShortcutsDialogV1, Mode> for Compositor {
        fn request(
            state: &mut Self,
            _client: &Client,
            dialog: &SkarnShortcutsDialogV1,
            request: skarn_shortcuts_dialog_v1::Request,
            mode: &Mode,
            _dh: &DisplayHandle,
            _data_init: &mut DataInit<'_, Self>,
        ) {
            use skarn_shortcuts_dialog_v1::{CancelReason, Request};
            let configure = *mode == Mode::Configure;
            let line = match request {
                Request::Destroy => "destroy".to_string(),
                Request::AddShortcut {
                    shortcut_id,
                    description,
                    preferred_trigger,
                    current_trigger,
                    flags,
                } => {
                    format!(
                        "add_shortcut {shortcut_id:?} {description:?} {preferred_trigger:?} {current_trigger:?} {flags:?}"
                    )
                }
                Request::Show => {
                    if configure {
                        dialog.cancelled(CancelReason::Unavailable);
                    } else {
                        dialog.assigned("toggle-recording".into(), "Ctrl+Alt+r".into(), "Ctrl+Alt+R".into());
                        dialog.assigned("push-to-talk".into(), String::new(), String::new());
                        dialog.done();
                    }
                    "show".to_string()
                }
                other => panic!("unexpected request {other:?}"),
            };
            let name = if configure { "configure" } else { "bind" };
            state.requests.push(format!("{name}.{line}"));
        }
    }

    impl Dispatch<SkarnPortalDialogV1, ()> for Compositor {
        fn request(
            state: &mut Self,
            _client: &Client,
            _dialog: &SkarnPortalDialogV1,
            request: skarn_portal_dialog_v1::Request,
            _: &(),
            _dh: &DisplayHandle,
            _data_init: &mut DataInit<'_, Self>,
        ) {
            match request {
                skarn_portal_dialog_v1::Request::Destroy => state.requests.push("dialog.destroy".into()),
                other => panic!("unexpected request {other:?}"),
            }
        }
    }

    impl Dispatch<SkarnColorPickerV1, ()> for Compositor {
        fn request(
            state: &mut Self,
            _client: &Client,
            _picker: &SkarnColorPickerV1,
            request: skarn_color_picker_v1::Request,
            _: &(),
            _dh: &DisplayHandle,
            _data_init: &mut DataInit<'_, Self>,
        ) {
            match request {
                skarn_color_picker_v1::Request::Destroy => state.requests.push("color_picker.destroy".into()),
                other => panic!("unexpected request {other:?}"),
            }
        }
    }

    impl Dispatch<ExtImageCaptureSourceV1, AllOutputsSource> for Compositor {
        fn request(
            state: &mut Self,
            _client: &Client,
            _source: &ExtImageCaptureSourceV1,
            request: ext_image_capture_source_v1::Request,
            _: &AllOutputsSource,
            _dh: &DisplayHandle,
            _data_init: &mut DataInit<'_, Self>,
        ) {
            match request {
                ext_image_capture_source_v1::Request::Destroy => state.requests.push("source.destroy".into()),
                other => panic!("unexpected request {other:?}"),
            }
        }
    }
}

/// The portal's side: wayland-client and the generated client code. Every object carries a
/// label as its user data, and every event is logged as `label.event arguments`.
mod portal {
    use std::os::fd::BorrowedFd;

    use skarn_protocols::portal::v1::client::{
        skarn_color_picker_v1::{self, SkarnColorPickerV1},
        skarn_notifier_v1::{self, SkarnNotifierV1},
        skarn_portal_dialog_v1::{self, SkarnPortalDialogV1},
        skarn_portal_manager_v1::{self, DialogFlags, SkarnPortalManagerV1},
        skarn_screencast_picker_v1::{self, PersistMode, SkarnScreencastPickerV1, SourceType},
        skarn_screenshot_manager_v1::SkarnScreenshotManagerV1,
        skarn_shortcut_v1::{self, SkarnShortcutV1},
        skarn_shortcuts_dialog_v1::{self, Mode, RowFlags, SkarnShortcutsDialogV1},
    };
    use wayland_client::protocol::{wl_callback, wl_registry};
    use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};
    use wayland_protocols::ext::image_capture_source::v1::client::ext_image_capture_source_v1::ExtImageCaptureSourceV1;

    use super::WINDOW;

    /// What a client saw: the globals its registry announced and the events, in order.
    #[derive(Default)]
    pub struct Portal {
        pub globals: Vec<(u32, String, u32)>,
        pub events: Vec<String>,
        pub syncs: usize,
    }

    impl Portal {
        /// The name and version of a global, if the registry announced it.
        pub fn global(&self, interface: &str) -> Option<(u32, u32)> {
            self.globals
                .iter()
                .find(|(_, name, _)| name == interface)
                .map(|&(name, _, version)| (name, version))
        }

        pub fn take_events(&mut self) -> Vec<String> {
            std::mem::take(&mut self.events)
        }

        fn log(&mut self, label: &str, line: String) {
            self.events.push(format!("{label}.{line}"));
        }
    }

    /// `activated`/`deactivated` time as `seconds.nanoseconds`.
    fn time(tv_sec_hi: u32, tv_sec_lo: u32, tv_nsec: u32) -> String {
        format!("{}.{tv_nsec:09}", (u64::from(tv_sec_hi) << 32) | u64::from(tv_sec_lo))
    }

    impl Dispatch<wl_registry::WlRegistry, ()> for Portal {
        fn event(
            state: &mut Self,
            _: &wl_registry::WlRegistry,
            event: wl_registry::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let wl_registry::Event::Global {
                name,
                interface,
                version,
            } = event
            {
                state.globals.push((name, interface, version));
            }
        }
    }

    impl Dispatch<wl_callback::WlCallback, ()> for Portal {
        fn event(
            state: &mut Self,
            _: &wl_callback::WlCallback,
            _: wl_callback::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            state.syncs += 1;
        }
    }

    impl Dispatch<SkarnPortalManagerV1, &'static str> for Portal {
        fn event(
            state: &mut Self,
            _: &SkarnPortalManagerV1,
            event: skarn_portal_manager_v1::Event,
            label: &&'static str,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            use skarn_portal_manager_v1::Event;
            let line = match event {
                Event::Capabilities { flags } => format!("capabilities {flags:?}"),
                Event::OutputIdentity {
                    name,
                    make,
                    model,
                    serial,
                } => {
                    format!("output_identity {name:?} {make:?} {model:?} {serial:?}")
                }
                Event::ExportEnvironment { name, value } => format!("export_environment {name:?} {value:?}"),
                Event::ExportEnvironmentDone => "export_environment_done".to_string(),
                Event::ToplevelInfo {
                    identifier,
                    width,
                    height,
                } => {
                    format!("toplevel_info {identifier:?} {width} {height}")
                }
                other => panic!("unexpected event {other:?}"),
            };
            state.log(label, line);
        }
    }

    impl Dispatch<SkarnScreenshotManagerV1, &'static str> for Portal {
        fn event(
            _: &mut Self,
            _: &SkarnScreenshotManagerV1,
            event: <SkarnScreenshotManagerV1 as Proxy>::Event,
            _: &&'static str,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            panic!("the screenshot manager has no events, got {event:?}");
        }
    }

    impl Dispatch<SkarnNotifierV1, &'static str> for Portal {
        fn event(
            state: &mut Self,
            _: &SkarnNotifierV1,
            event: skarn_notifier_v1::Event,
            label: &&'static str,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            use skarn_notifier_v1::Event;
            let line = match event {
                Event::Notify {
                    serial,
                    app_name,
                    app_icon,
                    summary,
                    body,
                    image,
                    file,
                    actions,
                    urgency,
                    timeout,
                } => format!(
                    "notify {serial} {app_name:?} {app_icon:?} {summary:?} {body:?} {image:?} {file:?} {actions:?} \
                     {urgency:?} {timeout}"
                ),
                other => panic!("unexpected event {other:?}"),
            };
            state.log(label, line);
        }
    }

    impl Dispatch<SkarnScreencastPickerV1, &'static str> for Portal {
        fn event(
            state: &mut Self,
            _: &SkarnScreencastPickerV1,
            event: skarn_screencast_picker_v1::Event,
            label: &&'static str,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            use skarn_screencast_picker_v1::Event;
            let line = match event {
                Event::SelectedOutput { name } => format!("selected_output {name:?}"),
                Event::SelectedToplevel {
                    identifier,
                    width,
                    height,
                } => {
                    format!("selected_toplevel {identifier:?} {width} {height}")
                }
                Event::SelectedAllOutputs => "selected_all_outputs".to_string(),
                Event::Done {
                    cursor_visible,
                    remember,
                } => format!("done {cursor_visible} {remember}"),
                Event::Cancelled { reason } => format!("cancelled {reason:?}"),
                other => panic!("unexpected event {other:?}"),
            };
            state.log(label, line);
        }
    }

    impl Dispatch<SkarnShortcutV1, &'static str> for Portal {
        fn event(
            state: &mut Self,
            _: &SkarnShortcutV1,
            event: skarn_shortcut_v1::Event,
            label: &&'static str,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            use skarn_shortcut_v1::Event;
            let line = match event {
                Event::Registered {
                    trigger,
                    trigger_description,
                } => {
                    format!("registered {trigger:?} {trigger_description:?}")
                }
                Event::Rejected { reason } => format!("rejected {reason:?}"),
                Event::Activated {
                    tv_sec_hi,
                    tv_sec_lo,
                    tv_nsec,
                    activation_token,
                } => {
                    format!("activated {} {activation_token:?}", time(tv_sec_hi, tv_sec_lo, tv_nsec))
                }
                Event::Deactivated {
                    tv_sec_hi,
                    tv_sec_lo,
                    tv_nsec,
                } => {
                    format!("deactivated {}", time(tv_sec_hi, tv_sec_lo, tv_nsec))
                }
                other => panic!("unexpected event {other:?}"),
            };
            state.log(label, line);
        }
    }

    impl Dispatch<SkarnShortcutsDialogV1, &'static str> for Portal {
        fn event(
            state: &mut Self,
            _: &SkarnShortcutsDialogV1,
            event: skarn_shortcuts_dialog_v1::Event,
            label: &&'static str,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            use skarn_shortcuts_dialog_v1::Event;
            let line = match event {
                Event::Assigned {
                    shortcut_id,
                    trigger,
                    trigger_description,
                } => {
                    format!("assigned {shortcut_id:?} {trigger:?} {trigger_description:?}")
                }
                Event::Done => "done".to_string(),
                Event::Cancelled { reason } => format!("cancelled {reason:?}"),
                other => panic!("unexpected event {other:?}"),
            };
            state.log(label, line);
        }
    }

    impl Dispatch<SkarnPortalDialogV1, &'static str> for Portal {
        fn event(
            state: &mut Self,
            _: &SkarnPortalDialogV1,
            event: skarn_portal_dialog_v1::Event,
            label: &&'static str,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            use skarn_portal_dialog_v1::Event;
            let line = match event {
                Event::Parent { found, app_id } => format!("parent {found} {app_id:?}"),
                Event::ParentClosed => "parent_closed".to_string(),
                other => panic!("unexpected event {other:?}"),
            };
            state.log(label, line);
        }
    }

    impl Dispatch<SkarnColorPickerV1, &'static str> for Portal {
        fn event(
            state: &mut Self,
            _: &SkarnColorPickerV1,
            event: skarn_color_picker_v1::Event,
            label: &&'static str,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            use skarn_color_picker_v1::Event;
            let line = match event {
                Event::Picked { output, x, y } => format!("picked {output:?} {x} {y}"),
                Event::Cancelled { reason } => format!("cancelled {reason:?}"),
                other => panic!("unexpected event {other:?}"),
            };
            state.log(label, line);
        }
    }

    impl Dispatch<ExtImageCaptureSourceV1, &'static str> for Portal {
        fn event(
            _: &mut Self,
            _: &ExtImageCaptureSourceV1,
            event: <ExtImageCaptureSourceV1 as Proxy>::Event,
            _: &&'static str,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            panic!("ext_image_capture_source_v1 has no events, got {event:?}");
        }
    }

    /// The objects [`exercise`] creates, alive until [`Objects::destroy`].
    pub struct Objects {
        source: ExtImageCaptureSourceV1,
        screencast_picker: SkarnScreencastPickerV1,
        grab: SkarnShortcutV1,
        unsafe_grab: SkarnShortcutV1,
        bind_dialog: SkarnShortcutsDialogV1,
        configure_dialog: SkarnShortcutsDialogV1,
        dialog: SkarnPortalDialogV1,
        screenshot_picker: SkarnScreencastPickerV1,
        color_picker: SkarnColorPickerV1,
        unparented_color_picker: SkarnColorPickerV1,
    }

    /// Sends every request of the three globals and of the objects they create, except the
    /// destructors: a picker configured for a restore that failed in part, two grabs, a bind and
    /// a configure dialog, a dialog client, two window queries, a screenshot picker, two colour
    /// pickers, and the answers to both notifications the notifier's bind sent.
    pub fn exercise(
        manager: &SkarnPortalManagerV1,
        screenshots: &SkarnScreenshotManagerV1,
        notifier: &SkarnNotifierV1,
        qh: &QueueHandle<Portal>,
        dialog_socket: BorrowedFd<'_>,
    ) -> Objects {
        manager.ready();
        let source = manager.create_all_outputs_source(qh, "source");

        let screencast_picker = manager.create_screencast_picker(qh, "screencast");
        screencast_picker.set_app("org.mozilla.firefox".into(), String::new());
        screencast_picker.set_parent_window("wayland:Rj9sWb5cQ2zhH3X1k0aB8dLmNpQrStUv".into());
        screencast_picker.set_source_types(SourceType::Monitor | SourceType::Window | SourceType::AllOutputs);
        screencast_picker.set_multiple(1);
        screencast_picker.set_cursor_visible(1);
        screencast_picker.set_persist(PersistMode::Persistent, 1);
        screencast_picker.preselect_output("DP-1".into());
        screencast_picker.preselect_toplevel(WINDOW.0.into());
        screencast_picker.preselect_all_outputs();
        screencast_picker.show();

        let grab = manager.register_shortcut(
            "com.obsproject.Studio".into(),
            "toggle-recording".into(),
            "CTRL+ALT+r".into(),
            qh,
            "grab",
        );
        let unsafe_grab =
            manager.register_shortcut("com.example.Bad".into(), "keylog".into(), "p".into(), qh, "unsafe_grab");

        let bind_dialog = manager.create_shortcuts_dialog(
            "com.obsproject.Studio".into(),
            String::new(),
            "x11:4600003".into(),
            Mode::Bind,
            qh,
            "bind",
        );
        bind_dialog.add_shortcut(
            "toggle-recording".into(),
            "Toggle recording".into(),
            Some("CTRL+ALT+r".into()),
            None,
            RowFlags::New,
        );
        bind_dialog.add_shortcut(
            "push-to-talk".into(),
            "Push to talk".into(),
            None,
            Some(String::new()),
            RowFlags::empty(),
        );
        bind_dialog.show();

        let configure_dialog = manager.create_shortcuts_dialog(
            "com.obsproject.Studio".into(),
            "OBS Studio".into(),
            String::new(),
            Mode::Configure,
            qh,
            "configure",
        );
        configure_dialog.show();

        let dialog =
            manager.create_dialog_client(dialog_socket, "x11:0x4600003".into(), DialogFlags::Modal, qh, "dialog");

        manager.query_toplevel(WINDOW.0.into());
        manager.query_toplevel("gone".into());

        let screenshot_picker = screenshots.create_screenshot_picker(qh, "screenshot");
        // A bit this version does not know reaches the compositor as it was sent.
        screenshot_picker.set_source_types(SourceType::Monitor | SourceType::from_bits_retain(8));
        screenshot_picker.show();
        let color_picker = screenshots.create_color_picker("x11:4600003".into(), qh, "color_picker");
        let unparented_color_picker = screenshots.create_color_picker(String::new(), qh, "unparented_color_picker");

        notifier.sent(1);
        notifier.failed(2, "no org.freedesktop.Notifications".into());

        Objects {
            source,
            screencast_picker,
            grab,
            unsafe_grab,
            bind_dialog,
            configure_dialog,
            dialog,
            screenshot_picker,
            color_picker,
            unparented_color_picker,
        }
    }

    impl Objects {
        /// Every object's version: a new_id takes the version of the object that created it.
        pub fn versions(&self) -> [u32; 10] {
            [
                self.source.version(),
                self.screencast_picker.version(),
                self.grab.version(),
                self.unsafe_grab.version(),
                self.bind_dialog.version(),
                self.configure_dialog.version(),
                self.dialog.version(),
                self.screenshot_picker.version(),
                self.color_picker.version(),
                self.unparented_color_picker.version(),
            ]
        }

        /// Every destructor, then the globals'.
        pub fn destroy(
            self,
            manager: SkarnPortalManagerV1,
            screenshots: SkarnScreenshotManagerV1,
            notifier: SkarnNotifierV1,
        ) {
            self.source.destroy();
            self.screencast_picker.destroy();
            self.grab.destroy();
            self.unsafe_grab.destroy();
            self.bind_dialog.destroy();
            self.configure_dialog.destroy();
            self.dialog.destroy();
            self.screenshot_picker.destroy();
            self.color_picker.destroy();
            self.unparented_color_picker.destroy();
            screenshots.destroy();
            notifier.destroy();
            manager.destroy();
        }
    }
}

/// The compositor's display and state.
struct Server {
    display: Display<Compositor>,
    state: Compositor,
}

impl Server {
    fn new() -> Self {
        let display = Display::new().expect("wayland display");
        Compositor::create_globals(&display.handle());
        Self {
            display,
            state: Compositor::default(),
        }
    }

    /// Inserts one end of a new socket pair as a client with `role`, as Skarn inserts the portal,
    /// and connects to the other end.
    fn connect(&mut self, role: Role) -> Peer {
        let (server_end, client_end) = UnixStream::pair().expect("socket pair");
        self.display
            .handle()
            .insert_client(server_end, Arc::new(ClientRole(role)))
            .expect("insert client");
        let conn = Connection::from_socket(client_end).expect("client connection");
        let queue = conn.new_event_queue();
        let registry = conn.display().get_registry(&queue.handle(), ());
        Peer {
            conn,
            queue,
            registry,
            state: Portal::default(),
        }
    }
}

/// One client connection.
struct Peer {
    conn: Connection,
    queue: EventQueue<Portal>,
    registry: WlRegistry,
    state: Portal,
}

impl Peer {
    /// Sends what is queued and returns once everything the compositor answered has been
    /// dispatched. Both sides run on this thread, so they take turns until the answer to a
    /// `wl_display.sync` sent last arrives.
    fn roundtrip(&mut self, server: &mut Server) {
        let syncs = self.state.syncs;
        let _callback = self.conn.display().sync(&self.queue.handle(), ());
        for _ in 0..16 {
            self.conn.flush().expect("client flush");
            server
                .display
                .dispatch_clients(&mut server.state)
                .expect("server dispatch");
            server.display.flush_clients().expect("server flush");
            self.queue.blocking_dispatch(&mut self.state).expect("client dispatch");
            if self.state.syncs > syncs {
                return;
            }
        }
        panic!("the compositor never answered wl_display.sync");
    }
}

#[test]
fn every_message_round_trips() {
    let mut server = Server::new();

    // An ordinary client never sees the portal globals ...
    let mut regular = server.connect(Role::Regular);
    regular.roundtrip(&mut server);
    assert_eq!(regular.state.global("skarn_portal_manager_v1"), None);
    assert_eq!(regular.state.global("skarn_screenshot_manager_v1"), None);
    assert_eq!(regular.state.global("skarn_notifier_v1"), None);

    // ... the portal sees all three, at version 1.
    let mut portal = server.connect(Role::Portal);
    portal.roundtrip(&mut server);
    let (manager_name, manager_version) = portal.state.global("skarn_portal_manager_v1").expect("manager global");
    let (screenshots_name, screenshots_version) = portal
        .state
        .global("skarn_screenshot_manager_v1")
        .expect("screenshot manager global");
    let (notifier_name, notifier_version) = portal.state.global("skarn_notifier_v1").expect("notifier global");
    assert_eq!((manager_version, screenshots_version, notifier_version), (1, 1, 1));

    let qh = portal.queue.handle();
    let manager: SkarnPortalManagerV1 = portal.registry.bind(manager_name, 1, &qh, "manager");
    let screenshots: SkarnScreenshotManagerV1 = portal.registry.bind(screenshots_name, 1, &qh, "screenshots");
    let notifier: SkarnNotifierV1 = portal.registry.bind(notifier_name, 1, &qh, "notifier");
    portal.roundtrip(&mut server);
    assert_eq!(
        portal.state.take_events(),
        [
            "manager.capabilities Value(Capability(Picker | AllOutputsSource | Shortcuts | DialogClients | CursorSessions))",
            r#"manager.output_identity "DP-1" "DEL" "DELL U2723QE" "7XK2F83""#,
            r#"manager.output_identity "HDMI-A-1" "" "" """#,
            r#"manager.export_environment "WAYLAND_DISPLAY" "wayland-1""#,
            r#"manager.export_environment "XDG_CURRENT_DESKTOP" "skarn""#,
            r#"manager.export_environment "XDG_SESSION_DESKTOP" "skarn""#,
            r#"manager.export_environment "XDG_SESSION_TYPE" "wayland""#,
            r#"manager.export_environment "DISPLAY" """#,
            "manager.export_environment_done",
            concat!(
                r#"notifier.notify 1 "Screenshot" "applets-screenshooter" "Screenshot saved" "#,
                r#""Saved as Screenshot_20260925_141503.png" "/run/user/1000/skarn/screenshots/7.png" "#,
                r#""/mnt/HDD/Pictures/Screenshots/Screenshot_20260925_141503.png" "#,
                "Value(Action(Open | ShowInFolder)) Value(Normal) -1",
            ),
            r#"notifier.notify 2 "Screenshot" "" "Screenshot failed" "" "" "" Value(Action(0x0)) Value(Critical) 0"#,
        ]
    );

    // Every request once. The dialog socket is one end of a pair, as the portal creates it; the
    // other end is what the file chooser would get as fd 3.
    let (skarn_end, mut chooser_end) = UnixStream::pair().expect("socket pair");
    let objects = portal::exercise(&manager, &screenshots, &notifier, &qh, skarn_end.as_fd());
    portal.roundtrip(&mut server);
    // The portal closes its copy once the request is sent.
    drop(skarn_end);
    assert_eq!(
        server.state.take_requests(),
        [
            "manager.ready",
            "manager.create_all_outputs_source",
            "manager.create_screencast_picker",
            r#"screencast.set_app "org.mozilla.firefox" """#,
            r#"screencast.set_parent_window "wayland:Rj9sWb5cQ2zhH3X1k0aB8dLmNpQrStUv""#,
            "screencast.set_source_types Value(SourceType(Monitor | Window | AllOutputs))",
            "screencast.set_multiple 1",
            "screencast.set_cursor_visible 1",
            "screencast.set_persist Value(Persistent) 1",
            r#"screencast.preselect_output "DP-1""#,
            r#"screencast.preselect_toplevel "f3a9c0de5b7a4e1f8d2c6b9a0e4f7d13""#,
            "screencast.preselect_all_outputs",
            "screencast.show",
            r#"manager.register_shortcut "com.obsproject.Studio" "toggle-recording" "CTRL+ALT+r""#,
            r#"manager.register_shortcut "com.example.Bad" "keylog" "p""#,
            r#"manager.create_shortcuts_dialog "com.obsproject.Studio" "" "x11:4600003" Value(Bind)"#,
            r#"bind.add_shortcut "toggle-recording" "Toggle recording" Some("CTRL+ALT+r") None Value(RowFlags(New))"#,
            r#"bind.add_shortcut "push-to-talk" "Push to talk" None Some("") Value(RowFlags(0x0))"#,
            "bind.show",
            r#"manager.create_shortcuts_dialog "com.obsproject.Studio" "OBS Studio" "" Value(Configure)"#,
            "configure.show",
            r#"manager.create_dialog_client "x11:0x4600003" Value(DialogFlags(Modal))"#,
            r#"manager.query_toplevel "f3a9c0de5b7a4e1f8d2c6b9a0e4f7d13""#,
            r#"manager.query_toplevel "gone""#,
            "screenshots.create_screenshot_picker",
            "screenshot.set_source_types Unknown(9)",
            "screenshot.show",
            r#"screenshots.create_color_picker "x11:4600003""#,
            r#"screenshots.create_color_picker """#,
            "notifier.sent 1",
            r#"notifier.failed 2 "no org.freedesktop.Notifications""#,
        ]
    );
    assert_eq!(
        portal.state.take_events(),
        [
            r#"screencast.selected_output "DP-1""#,
            r#"screencast.selected_toplevel "f3a9c0de5b7a4e1f8d2c6b9a0e4f7d13" 1280 800"#,
            "screencast.selected_all_outputs",
            "screencast.done 1 0",
            r#"grab.registered "Ctrl+Alt+r" "Ctrl+Alt+R""#,
            r#"grab.activated 4294967298.345000000 Some("skarn-activation-1")"#,
            "grab.deactivated 4294967298.400000000",
            "grab.activated 4294967299.000000000 None",
            "grab.deactivated 4294967299.100000000",
            "unsafe_grab.rejected Value(Unsafe)",
            r#"bind.assigned "toggle-recording" "Ctrl+Alt+r" "Ctrl+Alt+R""#,
            r#"bind.assigned "push-to-talk" "" """#,
            "bind.done",
            "configure.cancelled Value(Unavailable)",
            r#"dialog.parent 1 "org.gnome.Loupe""#,
            "dialog.parent_closed",
            r#"manager.toplevel_info "f3a9c0de5b7a4e1f8d2c6b9a0e4f7d13" 1280 800"#,
            r#"manager.toplevel_info "gone" 0 0"#,
            "screenshot.cancelled Value(ParentClosed)",
            r#"color_picker.picked "DP-1" 10 20"#,
            "unparented_color_picker.cancelled Value(Unavailable)",
        ]
    );

    // Everything created through a version-1 global is version 1, the all-outputs source included
    // (ext_image_capture_source_v1 has no other version).
    assert_eq!(objects.versions(), [1; 10]);

    // The fd crossed: what the chooser's end writes arrives on the socket Skarn received.
    let mut received = server.state.dialog_sockets.pop().expect("dialog socket");
    chooser_end.write_all(b"hello").expect("write to the chooser's end");
    let mut buf = [0; 5];
    received.read_exact(&mut buf).expect("read from Skarn's end");
    assert_eq!(&buf, b"hello");

    objects.destroy(manager, screenshots, notifier);
    portal.roundtrip(&mut server);
    assert_eq!(
        server.state.take_requests(),
        [
            "source.destroy",
            "screencast.destroy",
            "shortcut.destroy",
            "shortcut.destroy",
            "bind.destroy",
            "configure.destroy",
            "dialog.destroy",
            "screenshot.destroy",
            "color_picker.destroy",
            "color_picker.destroy",
            "screenshots.destroy",
            "notifier.destroy",
            "manager.destroy",
        ]
    );
}

/// `invalid_serial` crosses the wire as the notifier's protocol error: the stub posts it for a
/// serial it never notified, and the portal's connection ends with that code on that interface.
#[test]
fn invalid_serial_ends_the_portal_with_the_notifiers_error() {
    use skarn_protocols::portal::v1::client::skarn_notifier_v1::Error;

    let mut server = Server::new();
    let mut portal = server.connect(Role::Portal);
    portal.roundtrip(&mut server);
    let (name, _) = portal.state.global("skarn_notifier_v1").expect("notifier global");
    let qh = portal.queue.handle();
    let notifier: SkarnNotifierV1 = portal.registry.bind(name, 1, &qh, "notifier");
    portal.roundtrip(&mut server);
    assert_eq!(portal.state.take_events().len(), 2, "both notifications arrived");

    notifier.sent(3);
    portal.conn.flush().expect("client flush");
    server
        .display
        .dispatch_clients(&mut server.state)
        .expect("server dispatch");
    server.display.flush_clients().expect("server flush");
    assert!(
        portal.queue.blocking_dispatch(&mut portal.state).is_err(),
        "the connection ended"
    );
    let error = portal.conn.protocol_error().expect("a protocol error");
    assert_eq!(
        (error.object_interface.as_str(), error.code),
        ("skarn_notifier_v1", Error::InvalidSerial as u32),
        "{}",
        error.message
    );
    assert_eq!(server.state.take_requests(), ["notifier.sent 3"]);
}

/// Every interface stays version 1 (see the crate docs), and `query_toplevel`/`toplevel_info`
/// were appended to the manager, so every message that existed before them kept its opcode.
#[test]
fn versions_and_manager_opcodes_are_fixed() {
    use skarn_protocols::portal::v1::server::{
        skarn_color_picker_v1::SkarnColorPickerV1, skarn_notifier_v1::SkarnNotifierV1,
        skarn_portal_dialog_v1::SkarnPortalDialogV1, skarn_portal_manager_v1 as manager,
        skarn_remote_desktop_manager_v1::SkarnRemoteDesktopManagerV1, skarn_remote_session_v1::SkarnRemoteSessionV1,
        skarn_screencast_picker_v1::SkarnScreencastPickerV1, skarn_screenshot_manager_v1::SkarnScreenshotManagerV1,
        skarn_shortcut_v1::SkarnShortcutV1, skarn_shortcuts_dialog_v1::SkarnShortcutsDialogV1,
    };
    use wayland_server::Resource;

    for interface in [
        manager::SkarnPortalManagerV1::interface(),
        SkarnScreencastPickerV1::interface(),
        SkarnShortcutV1::interface(),
        SkarnShortcutsDialogV1::interface(),
        SkarnPortalDialogV1::interface(),
        SkarnScreenshotManagerV1::interface(),
        SkarnColorPickerV1::interface(),
        SkarnNotifierV1::interface(),
        SkarnRemoteDesktopManagerV1::interface(),
        SkarnRemoteSessionV1::interface(),
    ] {
        assert_eq!(interface.version, 1, "{}", interface.name);
    }

    assert_eq!(
        [
            manager::REQ_DESTROY_OPCODE,
            manager::REQ_READY_OPCODE,
            manager::REQ_CREATE_SCREENCAST_PICKER_OPCODE,
            manager::REQ_CREATE_ALL_OUTPUTS_SOURCE_OPCODE,
            manager::REQ_REGISTER_SHORTCUT_OPCODE,
            manager::REQ_CREATE_SHORTCUTS_DIALOG_OPCODE,
            manager::REQ_CREATE_DIALOG_CLIENT_OPCODE,
            manager::REQ_QUERY_TOPLEVEL_OPCODE,
        ],
        [0, 1, 2, 3, 4, 5, 6, 7]
    );
    assert_eq!(
        [
            manager::EVT_CAPABILITIES_OPCODE,
            manager::EVT_OUTPUT_IDENTITY_OPCODE,
            manager::EVT_EXPORT_ENVIRONMENT_OPCODE,
            manager::EVT_EXPORT_ENVIRONMENT_DONE_OPCODE,
            manager::EVT_TOPLEVEL_INFO_OPCODE,
        ],
        [0, 1, 2, 3, 4]
    );
}

/// S1 renamed the capture source of every output composed from "workspace" to "all outputs"
/// in the XML, since "workspace" now names a virtual desktop. A Wayland message is its
/// interface and opcode, which is its place among its kind, and an enum entry is its value, so
/// the rename must leave every interface, version, message, argument and value where it was: a
/// portal built from the old XML then still works with a Skarn built from the new one, and the
/// other way round. This compares the XML as it was before the rename (kept as a fixture) with
/// today's, element by element, with the old names mapped through [`wire::S1_RENAMES`]; any
/// other difference, or a rename not in the list, fails. The only additions allowed are whole
/// interfaces appended after the old ones ([`wire::S1_APPENDED`]), which is how the protocol
/// grows (a new portal-only global).
#[test]
fn the_all_outputs_rename_left_the_wire_unchanged() {
    let before = wire::describe(include_str!("fixtures/skarn-portal-v1-pre-s1.xml"), wire::S1_RENAMES);
    let now = wire::describe(include_str!("../protocols/skarn-portal-v1.xml"), &[]);
    assert!(
        before.len() > 100,
        "the description covers the protocol: {} lines",
        before.len()
    );
    for (line, (old, new)) in before.iter().zip(&now).enumerate() {
        assert_eq!(old, new, "line {line} of the wire description");
    }
    let appended: Vec<&str> = now[before.len().min(now.len())..]
        .iter()
        .filter_map(|line| line.strip_prefix("interface "))
        .filter_map(|line| line.split(' ').next())
        .collect();
    assert_eq!(appended, wire::S1_APPENDED, "only whole interfaces were appended");
    assert!(
        now.get(before.len()).is_none_or(|line| line.starts_with("interface ")),
        "no element was added to or removed from an old interface"
    );
    // Every rename was applied: the old names are gone from today's XML.
    for (_, _, old, new) in wire::S1_RENAMES {
        assert!(
            now.iter().any(|line| line.contains(&format!(" {new} "))),
            "{new} exists"
        );
        assert!(
            !now.iter().any(|line| line.contains(&format!(" {old} "))),
            "{old} is gone"
        );
    }
}

/// A description of a protocol XML as the wire sees it, for
/// [`the_all_outputs_rename_left_the_wire_unchanged`].
mod wire {
    /// (interface, element kind, old name, new name) of each element S1 renamed.
    pub const S1_RENAMES: &[(&str, &str, &str, &str)] = &[
        (
            "skarn_portal_manager_v1",
            "entry",
            "workspace_source",
            "all_outputs_source",
        ),
        (
            "skarn_portal_manager_v1",
            "request",
            "create_workspace_source",
            "create_all_outputs_source",
        ),
        ("skarn_screencast_picker_v1", "entry", "workspace", "all_outputs"),
        (
            "skarn_screencast_picker_v1",
            "request",
            "preselect_workspace",
            "preselect_all_outputs",
        ),
        (
            "skarn_screencast_picker_v1",
            "event",
            "selected_workspace",
            "selected_all_outputs",
        ),
    ];

    /// The interfaces appended to the protocol since, in order: S1's notifier, then remote
    /// control (`tests/remote.rs` sends their messages).
    pub const S1_APPENDED: &[&str] = &[
        "skarn_notifier_v1",
        "skarn_remote_desktop_manager_v1",
        "skarn_remote_session_v1",
    ];

    /// One line per interface, message, argument, enum and entry, in document order, with a
    /// message's opcode (its index among the interface's requests or events) and every
    /// attribute that reaches the wire or the generated code's types; descriptions and
    /// summaries are left out. Names are mapped through `renames` first.
    pub fn describe(xml: &str, renames: &[(&str, &str, &str, &str)]) -> Vec<String> {
        let document = roxmltree::Document::parse(xml).expect("the XML parses");
        let attribute = |node: roxmltree::Node, name: &str| node.attribute(name).unwrap_or("-").to_owned();
        let mut lines = Vec::new();
        for interface in document
            .root_element()
            .children()
            .filter(|node| node.has_tag_name("interface"))
        {
            let interface_name = attribute(interface, "name");
            let name = |kind: &str, node: roxmltree::Node| {
                let name = attribute(node, "name");
                renames
                    .iter()
                    .find(|(i, k, old, _)| *i == interface_name && *k == kind && *old == name)
                    .map_or(name, |(_, _, _, new)| (*new).to_owned())
            };
            lines.push(format!(
                "interface {interface_name} version {}",
                attribute(interface, "version")
            ));
            let (mut requests, mut events) = (0, 0);
            for element in interface.children().filter(|node| node.is_element()) {
                match element.tag_name().name() {
                    kind @ ("request" | "event") => {
                        let opcode = if kind == "request" { &mut requests } else { &mut events };
                        lines.push(format!(
                            "{interface_name} {kind} {opcode} {} type {} since {}",
                            name(kind, element),
                            attribute(element, "type"),
                            attribute(element, "since"),
                        ));
                        *opcode += 1;
                        for arg in element.children().filter(|node| node.has_tag_name("arg")) {
                            lines.push(format!(
                                "{interface_name} arg {} type {} interface {} allow-null {} enum {}",
                                attribute(arg, "name"),
                                attribute(arg, "type"),
                                attribute(arg, "interface"),
                                attribute(arg, "allow-null"),
                                attribute(arg, "enum"),
                            ));
                        }
                    }
                    "enum" => {
                        lines.push(format!(
                            "{interface_name} enum {} bitfield {} since {}",
                            attribute(element, "name"),
                            attribute(element, "bitfield"),
                            attribute(element, "since"),
                        ));
                        for entry in element.children().filter(|node| node.has_tag_name("entry")) {
                            lines.push(format!(
                                "{interface_name} entry {} value {} since {}",
                                name("entry", entry),
                                attribute(entry, "value"),
                                attribute(entry, "since"),
                            ));
                        }
                    }
                    _ => {}
                }
            }
        }
        lines
    }
}
