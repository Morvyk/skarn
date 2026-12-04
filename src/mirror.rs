//! Mirroring: an output that shows what another one shows.
//!
//! `[outputs."HDMI-A-1"] mirror = "DP-1"` (or `configure-output` with `mirror`) makes HDMI-A-1
//! a mirror of DP-1: a projector, a television or a second monitor turned to an audience that
//! shows the session's screen instead of being one more screen of it.
//!
//! A mirror is an output of the backend like any other, with its own mode, transform, colour
//! state, brightness and power, but it is no screen of the session: it is in no layout, has no
//! `wl_output`, no workspaces, no panel and no windows, and the pointer does not go there. Its
//! frames are the picture of the output it mirrors, pointer and overlays included, fitted into
//! its screen over black ([`fit`]; `crate::backend::surface::mirror` draws them). The output it
//! mirrors is drawn as if nothing mirrored it.
//!
//! Which output mirrors is decided from the configuration and from what is on, the same way
//! whenever it is asked ([`source`]): an output mirrors the one its `mirror` names while that
//! one is on and asks for no mirror itself. So a mirror shows a screen and never another
//! mirror, outputs that name each other are all screens, and when the mirrored output goes
//! (unplugged, disabled, behind the closed lid) its mirror is a screen again: the session is
//! never left without one. An output changes between the two by being taken down and set up
//! again, as `enabled` does it ([`Skarn::mirror_refresh`], once the outputs have settled).
//!
//! A mirror goes dark and comes back with the output it mirrors.

use smithay::{
    output::Output,
    utils::{Physical, Rectangle, Size},
};
use tracing::{info, warn};

use crate::state::Skarn;

/// The mirrors' part of the compositor state.
#[derive(Debug, Default)]
pub struct MirrorState {
    /// [`Skarn::mirror_refresh`] is to run once the outputs have settled.
    refresh_queued: bool,
}

/// The output `name` is to mirror, if any. `asks` answers for an output that is on what its
/// `mirror` holds (`Some(None)`: nothing), and `None` for one that is not on.
///
/// `name` mirrors the output it asks for when that one is another output, is on, and asks for
/// no mirror itself. An output that asks for one is thus never mirrored, whether it got what it
/// asked for or not: there are no mirrors of mirrors and no rings, and of the outputs that are
/// on at least one is a screen.
pub fn source(name: &str, asks: &dyn Fn(&str) -> Option<Option<String>>) -> Option<String> {
    let source = asks(name)??;
    (source != name && asks(&source) == Some(None)).then_some(source)
}

/// Where a picture of `picture` pixels goes on a screen of `screen` pixels: as large as fits
/// with its shape kept, in the middle. What it leaves free is black.
pub fn fit(picture: Size<i32, Physical>, screen: Size<i32, Physical>) -> Rectangle<i32, Physical> {
    if picture.w <= 0 || picture.h <= 0 || screen.w <= 0 || screen.h <= 0 {
        return Rectangle::from_size(screen);
    }
    let (pw, ph, sw, sh) = (
        i64::from(picture.w),
        i64::from(picture.h),
        i64::from(screen.w),
        i64::from(screen.h),
    );
    // The picture is wider than the screen (bars above and below) or not (bars at the sides).
    // Rounded to the nearest pixel; a picture of the screen's own shape fills it exactly.
    let (w, h) = if pw * sh >= sw * ph {
        (sw, ((ph * sw + pw / 2) / pw).clamp(1, sh))
    } else {
        (((pw * sh + ph / 2) / ph).clamp(1, sw), sh)
    };
    let (w, h) = (w as i32, h as i32);
    Rectangle::new(((screen.w - w) / 2, (screen.h - h) / 2).into(), (w, h).into())
}

impl Skarn {
    /// The output `name` is to mirror now ([`source`]), as its configuration and what is on say.
    /// "On" is having backend state, as a screen or as a mirror.
    pub(crate) fn mirror_source(&self, name: &str) -> Option<String> {
        source(name, &|output| {
            let config = self.output_config_live(output);
            let on = config.enabled && (output == name || self.mirror_role(output).is_some());
            on.then_some(config.mirror)
        })
    }

    /// What the output `name` is now: `None` when it is not on, `Some(None)` a screen,
    /// `Some(Some(source))` a mirror of `source`.
    pub(crate) fn mirror_role(&self, name: &str) -> Option<Option<String>> {
        self.backend
            .devices
            .values()
            .flat_map(|device| device.surfaces.values())
            .find(|surface| surface.output.name() == name)
            .map(|surface| surface.mirror.clone())
    }

    /// The output the output `name` mirrors now, if it is a mirror.
    pub(crate) fn mirror_of(&self, name: &str) -> Option<String> {
        self.mirror_role(name).flatten()
    }

    /// Every output that is a mirror now.
    pub(crate) fn mirror_outputs(&self) -> Vec<Output> {
        self.backend
            .devices
            .values()
            .flat_map(|device| device.surfaces.values())
            .filter(|surface| surface.mirror.is_some())
            .map(|surface| surface.output.clone())
            .collect()
    }

    /// The mirrors of the output `name`.
    pub(crate) fn mirrors_of(&self, name: &str) -> Vec<Output> {
        self.backend
            .devices
            .values()
            .flat_map(|device| device.surfaces.values())
            .filter(|surface| surface.mirror.as_deref() == Some(name))
            .map(|surface| surface.output.clone())
            .collect()
    }

    /// A mirror was set up: the output it shows draws its picture, and those who list the
    /// monitors are told.
    pub(crate) fn mirror_added(&mut self, mirror: &Output, source: &str) {
        info!(output = mirror.name(), source, "the output mirrors {source}");
        let shown = self.space.outputs().find(|output| output.name() == source).cloned();
        if let Some(shown) = shown {
            self.schedule_repaint_output(&shown);
            // Dark with the output it shows.
            if self.output_power(&shown) == crate::power::OutputPower::Off {
                self.set_output_power(mirror, crate::power::OutputPower::Off, crate::power::PowerCause::Mirror);
            }
        }
        self.schedule_repaint_output(mirror);
        self.ipc.notify(skarn_ipc::event::Event::OutputSettingsChanged {});
        // A monitor is on that was not: the lid may have the laptop's own screen go.
        self.lid_outputs_changed();
    }

    /// A mirror is being taken down.
    pub(crate) fn mirror_removed(&mut self, mirror: &Output) {
        info!(output = mirror.name(), "the output no longer mirrors");
        self.ipc.notify(skarn_ipc::event::Event::OutputSettingsChanged {});
        self.lid_outputs_changed();
    }

    /// An output came, is going or was configured: once that is done, some output may have to
    /// become a mirror (the output it names is on now) or a screen again (it went).
    pub(crate) fn mirror_outputs_changed(&mut self) {
        if self.mirror.refresh_queued {
            return;
        }
        self.mirror.refresh_queued = true;
        self.handle.insert_idle(|state| {
            state.mirror.refresh_queued = false;
            state.mirror_refresh();
        });
    }

    /// Whether the output `name` is on and is not what it is to be: a screen that is to mirror,
    /// a mirror that is to be a screen or to show another output.
    fn mirror_stale(&self, name: &str) -> bool {
        self.mirror_role(name).is_some_and(|role| role != self.mirror_source(name))
    }

    /// Makes every output what it is to be ([`Skarn::mirror_source`]): a screen or a mirror.
    /// One that changes is taken down and set up again. Does nothing when all are as they are
    /// to be.
    pub(crate) fn mirror_refresh(&mut self) {
        let mut changed = false;
        if let Some(headless) = &self.backend.headless {
            let names: Vec<String> = headless.connectors.iter().map(|spec| spec.name.clone()).collect();
            for name in names {
                if !self.mirror_stale(&name) {
                    continue;
                }
                if let Err(err) = self.apply_headless_output_config(&name) {
                    warn!(output = name, "mirror: {err}");
                }
                changed = true;
            }
        } else {
            let mut nodes: Vec<_> = self.backend.devices.keys().copied().collect();
            nodes.sort_by_key(|node| node.dev_id());
            for node in nodes {
                for (connector, crtc) in self.connectors_in_order(node) {
                    let name = crate::backend::apply::output_name(&connector);
                    if !self.mirror_stale(&name) {
                        continue;
                    }
                    let _ = self.apply_connector_config(node, &connector, crtc);
                    changed = true;
                }
            }
        }
        if changed {
            self.outputs_reconfigured();
        }
    }
}

#[cfg(test)]
mod tests;
