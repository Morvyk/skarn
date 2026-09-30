//! The subject builders: what a window, a layer surface or a panel surface looks like to the rule
//! engine (contract §2.3, §2.6). The engine itself ([`super::rules`]) is pure and knows no
//! Smithay; these functions read the facts from the live objects, exactly the ones the rules use.
//!
//! A builder takes the `uses` bits of the compiled rules and reads only what some rule matches on:
//! `/proc/<pid>/comm` of an X11 window's client, for one, is a file read that a rule set without a
//! `program` field never needs. The hash the evaluation skip compares is over the same facts, so a
//! fact nobody reads is neither fetched nor hashed.

use smithay::{
    desktop::{LayerSurface, Window},
    output::Output,
    reexports::wayland_server::Resource,
    wayland::shell::wlr_layer::Layer,
    xwayland::xwm::WmWindowType,
};

use super::{
    config::{LayerName, PanelKind},
    rules::{LayerSubject, LayerUses, PanelSubject, WindowSubject, WindowUses, X11Subject},
};
use crate::{
    client::ClientState,
    ipc::window_data::IpcWindowData,
    panel::host::{Band, SurfaceSpec},
    state::Skarn,
    window as win,
};

/// The rule engine's name for a layer-shell layer.
pub fn layer_name(layer: Layer) -> LayerName {
    match layer {
        Layer::Background => LayerName::Background,
        Layer::Bottom => LayerName::Bottom,
        Layer::Top => LayerName::Top,
        Layer::Overlay => LayerName::Overlay,
    }
}

/// `_NET_WM_WINDOW_TYPE` as a rule's `x11_type` spells it (the contract's words: underscores,
/// unlike the IPC's hyphens).
fn x11_type_word(kind: WmWindowType) -> &'static str {
    match kind {
        WmWindowType::DropdownMenu => "dropdown_menu",
        WmWindowType::Dialog => "dialog",
        WmWindowType::Menu => "menu",
        WmWindowType::Notification => "notification",
        WmWindowType::Normal => "normal",
        WmWindowType::PopupMenu => "popup_menu",
        WmWindowType::Splash => "splash",
        WmWindowType::Toolbar => "toolbar",
        WmWindowType::Tooltip => "tooltip",
        WmWindowType::Utility => "utility",
    }
}

/// The kind of a panel surface as far as its spec says today: the band, and for the popup band
/// whether it is a tooltip. A named popup (launcher, calendar, ...) or a menu is told apart only by
/// the `kind` field EFX.9 adds to [`SurfaceSpec`]; until then every other popup-band surface is the
/// catch-all [`PanelKind::Popup`]. EFX.9 replaces this function's body with `spec.kind`.
#[allow(dead_code)] // Called by the panel host (EFX.9).
pub fn panel_kind_of(spec: &SurfaceSpec) -> Option<PanelKind> {
    match spec.band {
        // Nothing is behind the wallpaper band: it has no kind (contract §2.7).
        Band::Wallpaper => None,
        Band::Bar => Some(PanelKind::Bar),
        Band::Toast => Some(PanelKind::Toast),
        Band::Secure => Some(PanelKind::Lock),
        Band::Popup if spec.is_tooltip() => Some(PanelKind::Tooltip),
        Band::Popup => Some(PanelKind::Popup),
    }
}

/// The subject of a panel surface described by `spec`; `None` for a surface the rules do not
/// address (the wallpaper band).
#[allow(dead_code)] // Called by the panel host (EFX.9).
pub fn panel_subject(spec: &SurfaceSpec) -> Option<PanelSubject> {
    Some(PanelSubject {
        kind: panel_kind_of(spec)?,
        output: spec.output.clone(),
    })
}

impl Skarn {
    /// The subject of `window`, with the facts `uses` names read from it and the others left at
    /// their defaults (the hash and the matchers never look at those).
    pub fn window_subject(&self, window: &Window, uses: WindowUses) -> WindowSubject {
        let x11 = window.x11_surface().map(|surface| X11Subject {
            class: surface.class(),
            instance: surface.instance(),
            types: surface
                .window_type()
                .map(|kind| vec![x11_type_word(kind).to_owned()])
                .unwrap_or_default(),
        });
        let set = &self.workspaces.set;
        let workspace = if uses.intersects(WindowUses::WORKSPACE | WindowUses::OUTPUT) {
            set.workspace_of(window).and_then(|id| set.get(id))
        } else {
            None
        };
        let (program, sandbox_app_id) = if uses.intersects(WindowUses::PROGRAM | WindowUses::SANDBOX_APP_ID) {
            let (_, _, program, sandbox) = self.ipc_window_process(window);
            (program, sandbox.and_then(|sandbox| sandbox.app_id))
        } else {
            (None, None)
        };
        let transient = win::transient_parent(window);
        WindowSubject {
            app_id: win::app_id(window),
            title: win::title(window),
            xwayland: x11.is_some(),
            x11,
            program,
            sandbox_app_id,
            focused: self.ipc.active.get() == Some(window),
            fullscreen: win::is_fullscreen(window),
            maximized: win::is_maximized(window),
            minimized: self.minimized.iter().any(|minimized| minimized.window == *window)
                || set.member(window).is_some_and(|member| member.minimized),
            urgent: win::is_urgent(window),
            floating: true,
            modal: transient.as_ref().is_some_and(|(_, modal)| *modal),
            dialog: transient.is_some(),
            server_decorated: win::wants_decorations(window),
            workspace: workspace.map(|ws| ws.reference().to_string()).unwrap_or_default(),
            output: workspace.and_then(|ws| ws.output.clone()).unwrap_or_default(),
            tags: if uses.contains(WindowUses::TAG) {
                IpcWindowData::of(window).tags()
            } else {
                Vec::new()
            },
        }
    }

    /// The subject of `layer`, which lives on `output`.
    pub fn layer_subject(&self, output: &Output, layer: &LayerSurface, uses: LayerUses) -> LayerSubject {
        let program = if uses.contains(LayerUses::PROGRAM) {
            layer
                .wl_surface()
                .client()
                .and_then(|client| client.get_data::<ClientState>().and_then(|state| state.program.clone()))
        } else {
            None
        };
        LayerSubject {
            namespace: layer.namespace().to_owned(),
            layer: layer_name(layer.layer()),
            output: output.name(),
            program,
        }
    }
}
