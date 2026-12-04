//! wlr-gamma-control-unstable-v1: a client sets the gamma table of an output. It is what
//! gammastep, wlsunset and wl-gammarelay drive.
//!
//! The table is the CRTC's own (KMS), so it costs nothing, shows in no capture and stays out of
//! the way of direct scanout. What follows from that:
//!
//! * An output has at most one control; a second one fails, as the protocol has it.
//! * A headless output has no table, and its controls fail.
//! * **An output in HDR has none either.** Its signal is PQ: ramps written for an SDR signal
//!   would bend every code value of real HDR content. A control fails there, and one that is
//!   live when its output enters HDR fails then, with the table put back. Skarn's own night
//!   light ([`crate::night_light`]) is what warms such an output: it knows what is HDR content
//!   and leaves it alone.
//! * The global is shown to regular clients only ([`may_control_gamma`]): it changes what the
//!   whole display shows.
//!
//! When a control goes (destroyed, its client gone, failed) the table it found is put back, and
//! so it is when Skarn exits. Coming back from another VT, whose master may have written its own,
//! the client's table is written again.

use std::{fs::File, io, os::fd::OwnedFd, os::unix::fs::FileExt};

use smithay::{
    backend::drm::DrmNode,
    output::{Output, WeakOutput},
    reexports::{
        drm::control::Device as ControlDevice,
        wayland_protocols_wlr::gamma_control::v1::server::{
            zwlr_gamma_control_manager_v1::{self, ZwlrGammaControlManagerV1},
            zwlr_gamma_control_v1::{self, ZwlrGammaControlV1},
        },
        wayland_server::{
            backend::{ClientId, GlobalId},
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
        },
    },
};
use tracing::{debug, info, warn};

use crate::{
    backend::device::OutputId,
    capture::policy::{client_class, may_control_gamma},
    state::Skarn,
};

const MANAGER_VERSION: u32 = 1;

/// The gamma-control global and the control each output has.
#[derive(Debug)]
pub struct GammaState {
    #[allow(dead_code)] // Kept for the global's lifetime; never removed.
    global: GlobalId,
    controls: Vec<Control>,
    /// A table in place of KMS's, for tests on outputs that have none.
    #[cfg(test)]
    pub fake: Option<Fake>,
}

impl GammaState {
    /// Creates `zwlr_gamma_control_manager_v1`, visible to the clients [`may_control_gamma`]
    /// lets through.
    pub fn new(dh: &DisplayHandle) -> GammaState {
        GammaState {
            global: dh.create_global::<Skarn, ZwlrGammaControlManagerV1, ()>(MANAGER_VERSION, ()),
            controls: Vec::new(),
            #[cfg(test)]
            fake: None,
        }
    }

    fn index_of(&self, object: &ZwlrGammaControlV1) -> Option<usize> {
        self.controls.iter().position(|control| &control.object == object)
    }

    fn index_for(&self, output: &Output) -> Option<usize> {
        self.controls.iter().position(|control| control.is_for(output))
    }
}

/// The one live control of an output.
#[derive(Debug)]
struct Control {
    object: ZwlrGammaControlV1,
    output: WeakOutput,
    /// The entries of one ramp.
    size: u32,
    /// The table found when the control was made, to put back.
    original: Option<Vec<u16>>,
    /// What the client set: the red, the green and the blue ramp, one after the other.
    ramps: Option<Vec<u16>>,
}

impl Control {
    fn is_for(&self, output: &Output) -> bool {
        self.output.upgrade().is_some_and(|mine| &mine == output)
    }
}

/// The table that changes nothing: every ramp a straight line over `size` entries.
pub fn identity(size: u32) -> Vec<u16> {
    let last = u64::from(size.max(2) - 1);
    let ramp = (0..u64::from(size)).map(|i| (i * 65535 / last) as u16);
    ramp.clone().chain(ramp.clone()).chain(ramp).collect()
}

/// Reads the table a client handed over: three ramps of `size` native-endian 16-bit entries
/// from the start of `fd`. Never waits for it: a descriptor that cannot be read at an offset (a
/// pipe) or holds less is an error.
fn read_table(fd: OwnedFd, size: u32) -> io::Result<Vec<u16>> {
    use rustix::fs::{fcntl_getfl, fcntl_setfl, OFlags};

    let flags = fcntl_getfl(&fd)?;
    fcntl_setfl(&fd, flags | OFlags::NONBLOCK)?;
    let mut bytes = vec![0u8; size as usize * 3 * 2];
    File::from(fd).read_exact_at(&mut bytes, 0)?;
    Ok(bytes.chunks_exact(2).map(|pair| u16::from_ne_bytes([pair[0], pair[1]])).collect())
}

/// A stand-in for a CRTC's table.
#[cfg(test)]
#[derive(Debug)]
pub struct Fake {
    pub size: u32,
    /// What is "on the CRTC".
    pub table: Vec<u16>,
    pub writes: usize,
    /// Refuse every write, as a driver might.
    pub refuse: bool,
}

impl Skarn {
    /// The entries of one ramp of the table `output` takes, or why it takes none.
    fn gamma_table_size(&self, output: &Output) -> Result<u32, &'static str> {
        let id = output.user_data().get::<OutputId>().ok_or("it is not an output of the backend")?;
        let device = self.backend.devices.get(&id.node).ok_or("its device is gone")?;
        let surface = device.surfaces.get(&id.crtc).ok_or("it is disabled")?;
        if surface.color.state.is_hdr() {
            return Err("it is in HDR, where a gamma table would bend HDR content");
        }
        #[cfg(test)]
        if let Some(fake) = &self.gamma.fake {
            return Ok(fake.size);
        }
        let kms = device.kms.as_ref().ok_or("a headless output has no gamma table")?;
        let info = kms
            .drm_output_manager
            .device()
            .device_fd()
            .get_crtc(id.crtc)
            .map_err(|_| "its CRTC cannot be read")?;
        match info.gamma_length() {
            0 | 1 => Err("its CRTC has no gamma table"),
            size => Ok(size),
        }
    }

    /// The table on the CRTC of `output` now.
    fn gamma_table_read(&self, output: &Output, size: u32) -> Option<Vec<u16>> {
        #[cfg(test)]
        if let Some(fake) = &self.gamma.fake {
            return Some(fake.table.clone());
        }
        let id = output.user_data().get::<OutputId>()?;
        let kms = self.backend.devices.get(&id.node)?.kms.as_ref()?;
        let size = size as usize;
        let (mut red, mut green, mut blue) = (vec![0u16; size], vec![0u16; size], vec![0u16; size]);
        kms.drm_output_manager
            .device()
            .device_fd()
            .get_gamma(id.crtc, &mut red, &mut green, &mut blue)
            .ok()?;
        red.extend(green);
        red.extend(blue);
        Some(red)
    }

    /// Writes `table` (three ramps, one after the other) to the CRTC of `output`. While the
    /// session is on another VT nothing is written and that is no failure:
    /// [`Skarn::gamma_reapply`] writes it when the session is back.
    fn gamma_table_write(&mut self, output: &Output, table: &[u16]) -> io::Result<()> {
        #[cfg(test)]
        if let Some(fake) = &mut self.gamma.fake {
            if fake.refuse {
                return Err(io::Error::other("refused"));
            }
            fake.table = table.to_vec();
            fake.writes += 1;
            return Ok(());
        }
        let gone = || io::Error::other("the output is gone");
        let id = output.user_data().get::<OutputId>().ok_or_else(gone)?;
        let kms = self
            .backend
            .devices
            .get(&id.node)
            .and_then(|device| device.kms.as_ref())
            .ok_or_else(gone)?;
        let device = kms.drm_output_manager.device();
        if !device.is_active() {
            debug!(output = output.name(), "the session is away: the gamma table is written when it is back");
            return Ok(());
        }
        let size = table.len() / 3;
        let (red, rest) = table.split_at(size);
        let (green, blue) = rest.split_at(size);
        device.device_fd().set_gamma(id.crtc, red, green, blue)
    }

    /// Puts back what `control` found on its output, if it changed anything.
    fn gamma_put_back(&mut self, control: &Control) {
        if control.ramps.is_none() {
            return;
        }
        let Some(output) = control.output.upgrade() else {
            return;
        };
        let table = control.original.clone().unwrap_or_else(|| identity(control.size));
        match self.gamma_table_write(&output, &table) {
            Ok(()) => info!(output = output.name(), "gamma table put back"),
            Err(err) => warn!(output = output.name(), "the gamma table could not be put back: {err}"),
        }
    }

    /// Ends the control of `output`, if it has one: the table is put back and the client told
    /// that its control failed.
    fn gamma_fail(&mut self, output: &Output, why: &str) {
        let Some(index) = self.gamma.index_for(output) else {
            return;
        };
        let control = self.gamma.controls.remove(index);
        info!(output = output.name(), "gamma control ended: {why}");
        self.gamma_put_back(&control);
        control.object.failed();
    }

    /// `output` is going away (the hook [`Skarn::on_output_removed`], while its CRTC is still
    /// Skarn's): its table is put back, for whatever the CRTC drives next.
    pub(crate) fn gamma_output_removed(&mut self, output: &Output) {
        self.gamma_fail(output, "the output is gone");
    }

    /// `output` changed its colour state: in HDR it takes no gamma table.
    pub(crate) fn gamma_output_color_changed(&mut self, output: &Output, hdr: bool) {
        if hdr {
            self.gamma_fail(output, "the output is in HDR now");
        }
    }

    /// The session is back on `node`: whatever another master wrote, the clients' tables are
    /// written again.
    pub(crate) fn gamma_reapply(&mut self, node: DrmNode) {
        let tables: Vec<(Output, Vec<u16>)> = self
            .gamma
            .controls
            .iter()
            .filter_map(|control| Some((control.output.upgrade()?, control.ramps.clone()?)))
            .filter(|(output, _)| output.user_data().get::<OutputId>().is_some_and(|id| id.node == node))
            .collect();
        for (output, table) in tables {
            if let Err(err) = self.gamma_table_write(&output, &table) {
                warn!(output = output.name(), "the gamma table could not be written again: {err}");
                self.gamma_fail(&output, "its table could not be written again");
            }
        }
    }

    /// Skarn is exiting: every table goes back to what it was, for whoever drives the outputs
    /// next.
    pub(crate) fn gamma_restore_all(&mut self) {
        for control in std::mem::take(&mut self.gamma.controls) {
            self.gamma_put_back(&control);
            control.object.failed();
        }
    }
}

impl GlobalDispatch<ZwlrGammaControlManagerV1, ()> for Skarn {
    fn bind(
        _state: &mut Skarn,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<ZwlrGammaControlManagerV1>,
        _data: &(),
        init: &mut DataInit<'_, Skarn>,
    ) {
        init.init(resource, ());
    }

    fn can_view(client: Client, _data: &()) -> bool {
        may_control_gamma(client_class(&client))
    }
}

impl Dispatch<ZwlrGammaControlManagerV1, ()> for Skarn {
    fn request(
        state: &mut Skarn,
        _client: &Client,
        _manager: &ZwlrGammaControlManagerV1,
        request: zwlr_gamma_control_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        init: &mut DataInit<'_, Skarn>,
    ) {
        let zwlr_gamma_control_manager_v1::Request::GetGammaControl { id, output } = request else {
            return;
        };
        let object = init.init(id, ());
        // An inert wl_output: the output is gone.
        let Some(output) = Output::from_resource(&output) else {
            object.failed();
            return;
        };
        if state.gamma.index_for(&output).is_some() {
            debug!(output = output.name(), "gamma control refused: the output has one already");
            object.failed();
            return;
        }
        match state.gamma_table_size(&output) {
            Ok(size) => {
                let original = state.gamma_table_read(&output, size);
                object.gamma_size(size);
                state.gamma.controls.push(Control {
                    object,
                    output: output.downgrade(),
                    size,
                    original,
                    ramps: None,
                });
            }
            Err(why) => {
                debug!(output = output.name(), "gamma control refused: {why}");
                object.failed();
            }
        }
    }
}

impl Dispatch<ZwlrGammaControlV1, ()> for Skarn {
    fn request(
        state: &mut Skarn,
        _client: &Client,
        object: &ZwlrGammaControlV1,
        request: zwlr_gamma_control_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _init: &mut DataInit<'_, Skarn>,
    ) {
        let zwlr_gamma_control_v1::Request::SetGamma { fd } = request else {
            return;
        };
        // A control that failed is inert.
        let Some(index) = state.gamma.index_of(object) else {
            return;
        };
        let size = state.gamma.controls[index].size;
        let table = match read_table(fd, size) {
            Ok(table) => table,
            Err(err) => {
                object.post_error(
                    zwlr_gamma_control_v1::Error::InvalidGamma,
                    format!("the gamma table is not three ramps of {size} 16-bit entries: {err}"),
                );
                return;
            }
        };
        let Some(output) = state.gamma.controls[index].output.upgrade() else {
            return;
        };
        match state.gamma_table_write(&output, &table) {
            Ok(()) => {
                if state.gamma.controls[index].ramps.is_none() {
                    info!(output = output.name(), size, "a client controls the gamma table");
                }
                state.gamma.controls[index].ramps = Some(table);
            }
            Err(err) => {
                warn!(output = output.name(), "the gamma table could not be written: {err}");
                // Whatever part of it was taken: back to what was there.
                state.gamma.controls[index].ramps = Some(table);
                state.gamma_fail(&output, "its table could not be written");
            }
        }
    }

    fn destroyed(state: &mut Skarn, _client: ClientId, object: &ZwlrGammaControlV1, _data: &()) {
        if let Some(index) = state.gamma.index_of(object) {
            let control = state.gamma.controls.remove(index);
            state.gamma_put_back(&control);
        }
    }
}

#[cfg(test)]
mod tests;
