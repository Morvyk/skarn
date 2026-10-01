//! `e2e-pq-window`: an xdg toplevel tagged PQ/BT.2020 through wp_color_management_v1, painting a
//! given luminance, for the HDR end-to-end tests (04 §4.5, HL-7, SH-5).
//!
//! ```text
//! e2e-pq-window [--app-id ID] [--size WxH] [--nits N] [--highlight N] [--scrgb]
//! ```
//!
//! The window is grey at `--nits` cd/m² (default 203, SDR white on an HDR output), PQ-encoded;
//! with `--highlight` its right half is at that luminance instead, so one window shows paper
//! white and a highlight side by side. The buffer is Xrgb2101010 when the compositor offers it
//! (10-bit PQ steps are fine enough to aim at a luminance), else Xrgb8888. It prints
//! `{"event":"ready","format":…}` once the image description is ready and the first buffer
//! committed, then runs until killed or closed.
//!
//! With `--scrgb` the window is tagged Windows scRGB (`create_windows_scrgb`: extended linear
//! sRGB, 1.0 = 80 cd/m²) instead. The buffer is Xrgb8888 (the harness has no FP16 client), whose
//! codes are linear light there, so grey `--nits` N is the code N / 80 and N is at most 80.

use std::process::ExitCode;

use serde_json::json;
use skarn_e2e::image::nits_to_pq;
use skarn_e2e::wl::{self, ShmBuffer, arg_value, emit};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer::WlBuffer, wl_compositor::WlCompositor, wl_registry::WlRegistry, wl_shm, wl_shm::WlShm,
    wl_shm_pool::WlShmPool, wl_surface::WlSurface,
};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::wp::color_management::v1::client::{
    wp_color_management_surface_v1::WpColorManagementSurfaceV1,
    wp_color_manager_v1::{self, WpColorManagerV1},
    wp_image_description_creator_params_v1::WpImageDescriptionCreatorParamsV1,
    wp_image_description_v1::{self, WpImageDescriptionV1},
};
use wayland_protocols::xdg::shell::client::{
    xdg_surface::{self, XdgSurface},
    xdg_toplevel::{self, XdgToplevel},
    xdg_wm_base::{self, XdgWmBase},
};

#[derive(Default)]
struct State {
    shm_formats: Vec<wl_shm::Format>,
    scrgb_supported: bool,
    description_ready: bool,
    description_failed: Option<String>,
    configured: Option<u32>,
    size: (u32, u32),
    closed: bool,
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("e2e-pq-window: {err}");
            emit(json!({ "error": err }));
            ExitCode::FAILURE
        }
    }
}

/// A PQ code value of `nits` at `bits` bits.
fn pq_code(nits: f64, bits: u32) -> u16 {
    (nits_to_pq(nits) * f64::from((1u32 << bits) - 1)).round() as u16
}

fn run(args: &[String]) -> Result<(), String> {
    let app_id = arg_value(args, "--app-id").unwrap_or("e2e-pq-window");
    let (width, height) = wl::parse_size(arg_value(args, "--size").unwrap_or("640x480"))?;
    let number = |name: &str, default: Option<f64>| -> Result<Option<f64>, String> {
        match arg_value(args, name) {
            Some(text) => text
                .parse::<f64>()
                .ok()
                .filter(|v| (0.0..=10_000.0).contains(v))
                .map(Some)
                .ok_or_else(|| format!("bad {name} {text:?}")),
            None => Ok(default),
        }
    };
    let nits = number("--nits", Some(203.0))?.unwrap_or(203.0);
    let highlight = number("--highlight", None)?;

    let conn = Connection::connect_to_env().map_err(|err| format!("cannot connect: {err}"))?;
    let (globals, mut queue) = registry_queue_init::<State>(&conn).map_err(|err| err.to_string())?;
    let qh = queue.handle();
    let compositor: WlCompositor = globals.bind(&qh, 4..=6, ()).map_err(|err| err.to_string())?;
    let shm: WlShm = globals.bind(&qh, 1..=1, ()).map_err(|err| err.to_string())?;
    let wm_base: XdgWmBase = globals.bind(&qh, 1..=6, ()).map_err(|err| err.to_string())?;
    let manager: WpColorManagerV1 = globals
        .bind(&qh, 1..=1, ())
        .map_err(|err| format!("no wp_color_manager_v1: {err}"))?;
    let mut state = State {
        size: (width, height),
        ..State::default()
    };
    queue.roundtrip(&mut state).map_err(|err| err.to_string())?;

    let scrgb = args.iter().any(|arg| arg == "--scrgb");
    if scrgb && !state.scrgb_supported {
        return Err("the compositor does not advertise windows_scrgb".into());
    }
    let description = if scrgb {
        manager.create_windows_scrgb(&qh, ())
    } else {
        let creator = manager.create_parametric_creator(&qh, ());
        creator.set_tf_named(wp_color_manager_v1::TransferFunction::St2084Pq);
        creator.set_primaries_named(wp_color_manager_v1::Primaries::Bt2020);
        creator.create(&qh, ())
    };
    while !state.description_ready && state.description_failed.is_none() {
        queue.blocking_dispatch(&mut state).map_err(|err| err.to_string())?;
    }
    if let Some(cause) = &state.description_failed {
        return Err(format!("the image description failed: {cause}"));
    }

    let surface = compositor.create_surface(&qh, ());
    let colour_surface = manager.get_surface(&surface, &qh, ());
    colour_surface.set_image_description(&description, wp_color_manager_v1::RenderIntent::Perceptual);
    let xdg_surface = wm_base.get_xdg_surface(&surface, &qh, ());
    let toplevel = xdg_surface.get_toplevel(&qh, ());
    toplevel.set_app_id(app_id.into());
    toplevel.set_title(app_id.into());
    surface.commit();

    let (format, bits) = if scrgb {
        (wl_shm::Format::Xrgb8888, 8)
    } else if state.shm_formats.contains(&wl_shm::Format::Xrgb2101010) {
        (wl_shm::Format::Xrgb2101010, 10)
    } else {
        (wl_shm::Format::Xrgb8888, 8)
    };
    // The buffer the surface shows, kept for as long as it does.
    let mut shown: Option<ShmBuffer> = None;
    while !state.closed {
        queue.blocking_dispatch(&mut state).map_err(|err| err.to_string())?;
        if let Some(serial) = state.configured.take() {
            xdg_surface.ack_configure(serial);
            if shown.is_none() {
                let (w, h) = state.size;
                // The PQ code of a luminance, or its linear scRGB code (1.0 = 80 cd/m²).
                let code = |nits: f64| {
                    if scrgb {
                        (nits / 80.0 * 255.0).round().clamp(0.0, 255.0) as u16
                    } else {
                        pq_code(nits, bits)
                    }
                };
                let mut pixels = wl::solid(format, w, h, [code(nits); 3]);
                if let Some(highlight) = highlight {
                    let bright = wl::solid(format, 1, 1, [code(highlight); 3]);
                    for row in pixels.chunks_exact_mut(w as usize * 4) {
                        for px in row[(w as usize / 2) * 4..].chunks_exact_mut(4) {
                            px.copy_from_slice(&bright);
                        }
                    }
                }
                let buffer = ShmBuffer::new(&shm, &qh, w, h, format, &pixels).map_err(|err| err.to_string())?;
                surface.attach(Some(&buffer.buffer), 0, 0);
                surface.damage_buffer(0, 0, w as i32, h as i32);
                surface.commit();
                shown = Some(buffer);
                emit(
                    json!({ "event": "ready", "format": format!("{format:?}"), "nits": nits, "highlight": highlight, "scrgb": scrgb }),
                );
            } else {
                surface.commit();
            }
        }
    }
    Ok(())
}

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: <WlRegistry as Proxy>::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlShm, ()> for State {
    fn event(state: &mut Self, _: &WlShm, event: wl_shm::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wl_shm::Event::Format {
            format: WEnum::Value(format),
        } = event
        {
            state.shm_formats.push(format);
        }
    }
}

impl Dispatch<XdgWmBase, ()> for State {
    fn event(
        _: &mut Self,
        wm_base: &XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm_base.pong(serial);
        }
    }
}

impl Dispatch<XdgSurface, ()> for State {
    fn event(
        state: &mut Self,
        _: &XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            state.configured = Some(serial);
        }
    }
}

impl Dispatch<XdgToplevel, ()> for State {
    fn event(
        state: &mut Self,
        _: &XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_toplevel::Event::Close = event {
            state.closed = true;
        }
    }
}

impl Dispatch<WpColorManagerV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &WpColorManagerV1,
        event: wp_color_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_color_manager_v1::Event::SupportedFeature {
            feature: WEnum::Value(wp_color_manager_v1::Feature::WindowsScrgb),
        } = event
        {
            state.scrgb_supported = true;
        }
    }
}

impl Dispatch<WpImageDescriptionV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &WpImageDescriptionV1,
        event: wp_image_description_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wp_image_description_v1::Event::Ready { .. } => state.description_ready = true,
            wp_image_description_v1::Event::Failed { cause, msg } => {
                state.description_failed = Some(format!("{cause:?}: {msg}"));
            }
            _ => {}
        }
    }
}

delegate_noop!(State: ignore WlCompositor);
delegate_noop!(State: ignore WlSurface);
delegate_noop!(State: ignore WlShmPool);
delegate_noop!(State: ignore WlBuffer);
delegate_noop!(State: ignore WpColorManagementSurfaceV1);
delegate_noop!(State: ignore WpImageDescriptionCreatorParamsV1);
