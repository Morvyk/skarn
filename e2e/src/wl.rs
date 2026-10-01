//! What the test clients and probes (`src/bin/`) share: shm buffers on memfds, pixel format
//! conversions, PNG output, a dispatch with a timeout, and the client bindings of
//! hyprland-toplevel-export, which the `wayland-protocols` crates do not have (vendored in
//! `e2e/protocols/`).
//!
//! shm buffers are read and written with `pread`/`pwrite` on the memfd rather than through a
//! mapping: the clients paint once and the probes read once, so there is nothing to gain from
//! `mmap` and no unsafe code to write.

use std::fs::File;
use std::io;
use std::os::fd::AsFd;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};
use wayland_client::globals::GlobalList;
use wayland_client::protocol::{
    wl_buffer::WlBuffer, wl_compositor::WlCompositor, wl_region::WlRegion, wl_shm, wl_shm_pool::WlShmPool,
    wl_surface::WlSurface,
};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle};
use wayland_protocols::ext::background_effect::v1::client::{
    ext_background_effect_manager_v1::ExtBackgroundEffectManagerV1,
    ext_background_effect_surface_v1::ExtBackgroundEffectSurfaceV1,
};
use wayland_protocols_plasma::blur::client::{
    org_kde_kwin_blur::OrgKdeKwinBlur, org_kde_kwin_blur_manager::OrgKdeKwinBlurManager,
};

/// The client side of hyprland-toplevel-export-v1 (version 2: frames of wlr-foreign-toplevel
/// handles).
pub mod hyprland_toplevel_export {
    #![allow(dead_code, non_camel_case_types, unused_unsafe, unused_variables)]
    #![allow(non_upper_case_globals, non_snake_case, unused_imports)]
    #![allow(missing_docs, clippy::all)]

    use wayland_client;
    use wayland_client::protocol::*;
    use wayland_protocols_wlr::foreign_toplevel::v1::client::*;

    pub mod __interfaces {
        use wayland_client::protocol::__interfaces::*;
        use wayland_protocols_wlr::foreign_toplevel::v1::client::__interfaces::*;
        wayland_scanner::generate_interfaces!("protocols/hyprland-toplevel-export-v1.xml");
    }
    use self::__interfaces::*;

    wayland_scanner::generate_client_code!("protocols/hyprland-toplevel-export-v1.xml");
}

/// A buffer on a memfd.
pub struct ShmBuffer {
    pub buffer: WlBuffer,
    pub file: File,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub format: wl_shm::Format,
}

impl ShmBuffer {
    /// Makes a `width` × `height` buffer of `format` (4 bytes a pixel) holding `bytes` (empty:
    /// zeros). The pool is destroyed at once; the buffer keeps the memory.
    pub fn new<D>(
        shm: &wl_shm::WlShm,
        qh: &QueueHandle<D>,
        width: u32,
        height: u32,
        format: wl_shm::Format,
        bytes: &[u8],
    ) -> io::Result<ShmBuffer>
    where
        D: Dispatch<WlShmPool, ()> + Dispatch<WlBuffer, ()> + 'static,
    {
        let stride = width * 4;
        let len = stride as usize * height as usize;
        let fd = rustix::fs::memfd_create("skarn-e2e", rustix::fs::MemfdFlags::CLOEXEC)?;
        let file = File::from(fd);
        file.set_len(len as u64)?;
        if !bytes.is_empty() {
            assert_eq!(bytes.len(), len, "the pixels do not fill the buffer");
            file.write_all_at(bytes, 0)?;
        }
        let pool = shm.create_pool(file.as_fd(), len as i32, qh, ());
        let buffer = pool.create_buffer(0, width as i32, height as i32, stride as i32, format, qh, ());
        pool.destroy();
        Ok(ShmBuffer {
            buffer,
            file,
            width,
            height,
            stride,
            format,
        })
    }

    /// The buffer's bytes.
    pub fn read(&self) -> io::Result<Vec<u8>> {
        let mut bytes = vec![0; self.stride as usize * self.height as usize];
        self.file.read_exact_at(&mut bytes, 0)?;
        Ok(bytes)
    }

    /// Its pixels as RGB bytes.
    pub fn rgb(&self) -> Result<Vec<u8>, String> {
        let bytes = self.read().map_err(|err| err.to_string())?;
        to_rgb(self.format, &bytes, self.width, self.height, self.stride)
    }
}

/// `width` × `height` pixels of one colour in `format` (4 bytes a pixel, little endian).
/// Formats with 8 bits a channel take the colour as it is; `Xrgb2101010` takes it in 10 bits.
pub fn solid(format: wl_shm::Format, width: u32, height: u32, rgb: [u16; 3]) -> Vec<u8> {
    let [r, g, b] = rgb.map(u32::from);
    let pixel: u32 = match format {
        wl_shm::Format::Xrgb8888 | wl_shm::Format::Argb8888 => 0xff00_0000 | r << 16 | g << 8 | b,
        wl_shm::Format::Xbgr8888 | wl_shm::Format::Abgr8888 => 0xff00_0000 | b << 16 | g << 8 | r,
        wl_shm::Format::Xrgb2101010 | wl_shm::Format::Argb2101010 => 0xc000_0000 | r << 20 | g << 10 | b,
        other => panic!("the test clients do not paint {other:?}"),
    };
    pixel.to_le_bytes().repeat(width as usize * height as usize)
}

/// A uniform alpha as the byte a buffer holds: `0.5` is 128 (the nearest of 255 steps, halves up),
/// so a test's expected blend is `128 / 255`, not exactly one half.
pub fn alpha_byte(alpha: f32) -> u8 {
    (alpha.clamp(0.0, 1.0) * 255.0).round() as u8
}

/// Parses an alpha, `0` to `1`, as the byte of [`alpha_byte`].
pub fn parse_alpha(text: &str) -> Result<u8, String> {
    let bad = || format!("bad alpha {text:?} (0 to 1)");
    let alpha: f32 = text.parse().map_err(|_| bad())?;
    if !(0.0..=1.0).contains(&alpha) {
        return Err(bad());
    }
    Ok(alpha_byte(alpha))
}

/// One Argb8888 pixel (little endian bytes) of `rgb` at `alpha`, **premultiplied** as wl_shm
/// wants it: each channel is scaled by the alpha and rounded. Alpha 255 is [`solid`]'s pixel.
pub fn argb_pixel(rgb: [u8; 3], alpha: u8) -> [u8; 4] {
    let scale = |c: u8| ((u32::from(c) * u32::from(alpha) + 127) / 255) as u8;
    [scale(rgb[2]), scale(rgb[1]), scale(rgb[0]), alpha]
}

/// The shm format of [`tinted`]'s bytes: Argb8888 with an alpha, else Xrgb8888 (the buffer the
/// opaque probes have always made).
pub fn tinted_format(alpha: Option<u8>) -> wl_shm::Format {
    if alpha.is_some() {
        wl_shm::Format::Argb8888
    } else {
        wl_shm::Format::Xrgb8888
    }
}

/// `width` × `height` pixels of `left`, or, with `right`, of `left` for the columns `x < width / 2`
/// and of `right` from there on (the "wallpaper" of the effect scenarios: an edge in the middle
/// that blur softens), all at the uniform premultiplied `alpha` (`None`: opaque). The format is
/// [`tinted_format`]`(alpha)`.
pub fn tinted(width: u32, height: u32, left: [u8; 3], right: Option<[u8; 3]>, alpha: Option<u8>) -> Vec<u8> {
    let alpha = alpha.unwrap_or(0xff);
    let half = width / 2;
    let (l, r) = (argb_pixel(left, alpha), argb_pixel(right.unwrap_or(left), alpha));
    let mut row = Vec::with_capacity(width as usize * 4);
    for x in 0..width {
        row.extend(if x < half { l } else { r });
    }
    row.repeat(height as usize)
}

/// A rectangle `(x, y, width, height)` in surface-local coordinates.
pub type Rect = (i32, i32, i32, i32);

/// Parses `X,Y,W,H[;X,Y,W,H…]`: the regions of `--bg-effect` and `--kde-blur`. The origin may be
/// negative (a region is clipped to the surface), the size must be positive.
pub fn parse_rects(text: &str) -> Result<Vec<Rect>, String> {
    let bad = || format!("bad region {text:?} (X,Y,W,H[;X,Y,W,H…])");
    let mut rects = Vec::new();
    for part in text.split(';') {
        let numbers: Vec<i32> = part
            .split(',')
            .map(|n| n.trim().parse().map_err(|_| bad()))
            .collect::<Result<_, _>>()?;
        let [x, y, w, h] = numbers[..] else {
            return Err(bad());
        };
        if w <= 0 || h <= 0 {
            return Err(bad());
        }
        rects.push((x, y, w, h));
    }
    Ok(rects)
}

/// What to ask of `ext_background_effect_surface_v1` (the `--bg-effect` flags and the `bg-effect`
/// stdin command).
#[derive(Debug, PartialEq, Eq)]
pub enum BgEffect {
    /// `set_blur_region` of these rectangles.
    Set(Vec<Rect>),
    /// `set_blur_region(null)`: the effect is removed at the next commit.
    Null,
    /// Destroy the effect object (its regions are removed at the next commit).
    Destroy,
}

impl BgEffect {
    /// `X,Y,W,H[;…]`, `null` or `destroy`.
    pub fn parse(text: &str) -> Result<BgEffect, String> {
        match text.trim() {
            "null" => Ok(BgEffect::Null),
            "destroy" => Ok(BgEffect::Destroy),
            rects => parse_rects(rects).map(BgEffect::Set),
        }
    }
}

/// What to ask of `org_kde_kwin_blur` (`--kde-blur`, the `kde-blur` stdin command).
#[derive(Debug, PartialEq, Eq)]
pub enum KdeBlur {
    /// `set_region` of these rectangles; `None` is the null region, which KDE means as the whole
    /// surface.
    Set(Option<Vec<Rect>>),
    /// `org_kde_kwin_blur_manager.unset` and release the object.
    Off,
}

impl KdeBlur {
    /// Nothing (the whole surface), `X,Y,W,H[;…]` or `off`.
    pub fn parse(text: &str) -> Result<KdeBlur, String> {
        match text.trim() {
            "" => Ok(KdeBlur::Set(None)),
            "off" => Ok(KdeBlur::Off),
            rects => parse_rects(rects).map(|rects| KdeBlur::Set(Some(rects))),
        }
    }
}

fn rects_json(rects: &[Rect]) -> Value {
    Value::Array(rects.iter().map(|&(x, y, w, h)| json!([x, y, w, h])).collect())
}

/// The `bg-effect-capabilities` line for a `capabilities` event: the raw flags and whether `blur`
/// (bit 0) is in them.
pub fn capabilities_json(flags: u32) -> Value {
    json!({ "event": "bg-effect-capabilities", "flags": flags, "blur": flags & 1 != 0 })
}

/// A client's two ways of asking for blur behind its surface: `ext_background_effect_v1` and
/// KDE's `org_kde_kwin_blur`. Either global may be missing (a compositor that does not implement
/// it, as Skarn before EFX.5): the requests then report `unsupported` instead of failing, so the
/// probes run against any compositor and the scenario decides what the answer must be.
#[derive(Default)]
pub struct EffectClient {
    ext_manager: Option<ExtBackgroundEffectManagerV1>,
    kde_manager: Option<OrgKdeKwinBlurManager>,
    ext: Option<ExtBackgroundEffectSurfaceV1>,
    kde: Option<OrgKdeKwinBlur>,
}

impl EffectClient {
    /// Binds whichever of the two managers the compositor offers. The manager's `capabilities`
    /// event is for the caller's `Dispatch` (report it with [`capabilities_json`]).
    pub fn bind<D>(globals: &GlobalList, qh: &QueueHandle<D>) -> EffectClient
    where
        D: Dispatch<ExtBackgroundEffectManagerV1, ()> + Dispatch<OrgKdeKwinBlurManager, ()> + 'static,
    {
        EffectClient {
            ext_manager: globals.bind(qh, 1..=1, ()).ok(),
            kde_manager: globals.bind(qh, 1..=1, ()).ok(),
            ext: None,
            kde: None,
        }
    }

    /// A wl_region of `rects`.
    fn region<D>(compositor: &WlCompositor, qh: &QueueHandle<D>, rects: &[Rect]) -> WlRegion
    where
        D: Dispatch<WlRegion, ()> + 'static,
    {
        let region = compositor.create_region(qh, ());
        for &(x, y, w, h) in rects {
            region.add(x, y, w, h);
        }
        region
    }

    /// Makes the request and returns the line to report: `{"event":"bg-effect","status":…}` with
    /// `set` (and `regions`), `removed`, `destroyed` or `unsupported`. It does not commit: the
    /// effect is double-buffered, so the caller commits the surface.
    pub fn bg_effect<D>(
        &mut self,
        compositor: &WlCompositor,
        surface: &WlSurface,
        qh: &QueueHandle<D>,
        request: &BgEffect,
    ) -> Value
    where
        D: Dispatch<ExtBackgroundEffectSurfaceV1, ()> + Dispatch<WlRegion, ()> + 'static,
    {
        let Some(manager) = &self.ext_manager else {
            return json!({ "event": "bg-effect", "status": "unsupported" });
        };
        if let BgEffect::Destroy = request {
            if let Some(effect) = self.ext.take() {
                effect.destroy();
            }
            return json!({ "event": "bg-effect", "status": "destroyed" });
        }
        let effect = self
            .ext
            .get_or_insert_with(|| manager.get_background_effect(surface, qh, ()));
        match request {
            BgEffect::Set(rects) => {
                let region = Self::region(compositor, qh, rects);
                effect.set_blur_region(Some(&region));
                region.destroy();
                json!({ "event": "bg-effect", "status": "set", "regions": rects_json(rects) })
            }
            _ => {
                effect.set_blur_region(None);
                json!({ "event": "bg-effect", "status": "removed" })
            }
        }
    }

    /// The same for KDE's blur: `{"event":"kde-blur","status":…}` with `set` (`regions` is `null`
    /// for the whole surface), `unset` or `unsupported`. `commit` is sent on the blur object; the
    /// caller commits the surface.
    pub fn kde_blur<D>(
        &mut self,
        compositor: &WlCompositor,
        surface: &WlSurface,
        qh: &QueueHandle<D>,
        request: &KdeBlur,
    ) -> Value
    where
        D: Dispatch<OrgKdeKwinBlur, ()> + Dispatch<WlRegion, ()> + 'static,
    {
        let Some(manager) = &self.kde_manager else {
            return json!({ "event": "kde-blur", "status": "unsupported" });
        };
        match request {
            KdeBlur::Off => {
                manager.unset(surface);
                if let Some(blur) = self.kde.take() {
                    blur.release();
                }
                json!({ "event": "kde-blur", "status": "unset" })
            }
            KdeBlur::Set(rects) => {
                let blur = self.kde.get_or_insert_with(|| manager.create(surface, qh, ()));
                match rects {
                    Some(rects) => {
                        let region = Self::region(compositor, qh, rects);
                        blur.set_region(Some(&region));
                        region.destroy();
                    }
                    None => blur.set_region(None),
                }
                blur.commit();
                json!({ "event": "kde-blur", "status": "set", "regions": rects.as_deref().map(rects_json) })
            }
        }
    }
}

/// Pixels of a 4-byte shm `format` (the wl_shm code) as RGB bytes, rows of `stride` bytes.
pub fn to_rgb(format: wl_shm::Format, bytes: &[u8], width: u32, height: u32, stride: u32) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(width as usize * height as usize * 3);
    for row in 0..height as usize {
        let start = row * stride as usize;
        let line = bytes
            .get(start..start + width as usize * 4)
            .ok_or("the buffer is smaller than its size says")?;
        for px in line.chunks_exact(4) {
            let v = u32::from_le_bytes([px[0], px[1], px[2], px[3]]);
            let rgb = match format {
                wl_shm::Format::Xrgb8888 | wl_shm::Format::Argb8888 => [(v >> 16) as u8, (v >> 8) as u8, v as u8],
                wl_shm::Format::Xbgr8888 | wl_shm::Format::Abgr8888 => [v as u8, (v >> 8) as u8, (v >> 16) as u8],
                wl_shm::Format::Xrgb2101010 | wl_shm::Format::Argb2101010 => {
                    [(v >> 22) as u8, (v >> 12) as u8, (v >> 2) as u8]
                }
                wl_shm::Format::Xbgr2101010 | wl_shm::Format::Abgr2101010 => {
                    [(v >> 2) as u8, (v >> 12) as u8, (v >> 22) as u8]
                }
                other => return Err(format!("cannot read {other:?} pixels")),
            };
            out.extend(rgb);
        }
    }
    Ok(out)
}

/// Writes RGB bytes as an 8-bit PNG.
pub fn write_png(path: &Path, width: u32, height: u32, rgb: &[u8]) -> Result<(), String> {
    let file = File::create(path).map_err(|err| format!("{}: {err}", path.display()))?;
    let mut encoder = png::Encoder::new(io::BufWriter::new(file), width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().map_err(|err| err.to_string())?;
    writer.write_image_data(rgb).map_err(|err| err.to_string())
}

/// Parses `RRGGBB` (with or without `#`).
pub fn parse_colour(text: &str) -> Result<[u8; 3], String> {
    let hex = text.trim_start_matches('#');
    let bad = || format!("bad colour {text:?} (RRGGBB)");
    if hex.len() != 6 {
        return Err(bad());
    }
    let channel = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).map_err(|_| bad());
    Ok([channel(0)?, channel(2)?, channel(4)?])
}

/// Parses `WxH`.
pub fn parse_size(text: &str) -> Result<(u32, u32), String> {
    let bad = || format!("bad size {text:?} (WxH)");
    let (w, h) = text.split_once('x').ok_or_else(bad)?;
    let w: u32 = w.parse().map_err(|_| bad())?;
    let h: u32 = h.parse().map_err(|_| bad())?;
    if w == 0 || h == 0 || w > 16384 || h > 16384 {
        return Err(bad());
    }
    Ok((w, h))
}

/// Dispatches what arrives within `timeout` (`None`: waits for something), flushing first.
/// Returns the number of events dispatched.
pub fn dispatch_timeout<D>(
    conn: &Connection,
    queue: &mut EventQueue<D>,
    state: &mut D,
    timeout: Option<Duration>,
) -> Result<usize, String> {
    conn.flush().map_err(|err| err.to_string())?;
    let pending = queue.dispatch_pending(state).map_err(|err| err.to_string())?;
    if pending > 0 {
        return Ok(pending);
    }
    let Some(guard) = queue.prepare_read() else {
        return queue.dispatch_pending(state).map_err(|err| err.to_string());
    };
    let ready = {
        let fd = guard.connection_fd();
        let mut fds = [rustix::event::PollFd::new(&fd, rustix::event::PollFlags::IN)];
        let timespec = timeout.map(|t| rustix::event::Timespec {
            tv_sec: t.as_secs() as i64,
            tv_nsec: i64::from(t.subsec_nanos()),
        });
        loop {
            match rustix::event::poll(&mut fds, timespec.as_ref()) {
                Ok(n) => break n > 0,
                Err(rustix::io::Errno::INTR) => continue,
                Err(err) => return Err(err.to_string()),
            }
        }
    };
    if ready {
        read(guard)?;
    }
    queue.dispatch_pending(state).map_err(|err| err.to_string())
}

/// Reads what the socket has. A wake-up without a complete message is `WouldBlock`, which is
/// not an error: the next poll waits for the rest.
fn read(guard: wayland_client::backend::ReadEventsGuard) -> Result<(), String> {
    match guard.read() {
        Ok(_) => Ok(()),
        Err(wayland_client::backend::WaylandError::Io(err)) if err.kind() == io::ErrorKind::WouldBlock => Ok(()),
        Err(err) => Err(err.to_string()),
    }
}

/// Lines arriving on stdin, read without blocking alongside the Wayland connection: how the
/// harness tells a client what to do next (`colour 0000ff`, `unlock`).
#[derive(Default)]
pub struct StdinLines {
    buf: Vec<u8>,
    eof: bool,
}

impl StdinLines {
    /// Takes what is readable on stdin now; complete lines are returned.
    fn read(&mut self) -> Vec<String> {
        use std::io::Read;
        let mut chunk = [0u8; 4096];
        match io::stdin().lock().read(&mut chunk) {
            Ok(0) | Err(_) => self.eof = true,
            Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
        }
        let mut lines = Vec::new();
        while let Some(end) = self.buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.buf.drain(..=end).collect();
            lines.push(String::from_utf8_lossy(&line[..end]).trim().to_owned());
        }
        lines
    }
}

/// [`dispatch_timeout`] that also watches stdin: returns the complete lines that arrived.
pub fn dispatch_with_stdin<D>(
    conn: &Connection,
    queue: &mut EventQueue<D>,
    state: &mut D,
    stdin: &mut StdinLines,
    timeout: Option<Duration>,
) -> Result<Vec<String>, String> {
    conn.flush().map_err(|err| err.to_string())?;
    if queue.dispatch_pending(state).map_err(|err| err.to_string())? > 0 {
        return Ok(Vec::new());
    }
    let Some(guard) = queue.prepare_read() else {
        queue.dispatch_pending(state).map_err(|err| err.to_string())?;
        return Ok(Vec::new());
    };
    let (wayland, input) = {
        let fd = guard.connection_fd();
        let stdin_fd = io::stdin();
        let stdin_fd = stdin_fd.as_fd();
        let mut fds = vec![rustix::event::PollFd::new(&fd, rustix::event::PollFlags::IN)];
        if !stdin.eof {
            fds.push(rustix::event::PollFd::new(&stdin_fd, rustix::event::PollFlags::IN));
        }
        let timespec = timeout.map(|t| rustix::event::Timespec {
            tv_sec: t.as_secs() as i64,
            tv_nsec: i64::from(t.subsec_nanos()),
        });
        loop {
            match rustix::event::poll(&mut fds, timespec.as_ref()) {
                Ok(_) => break,
                Err(rustix::io::Errno::INTR) => continue,
                Err(err) => return Err(err.to_string()),
            }
        }
        let ready = |i: usize| fds.get(i).is_some_and(|fd| !fd.revents().is_empty());
        (ready(0), ready(1))
    };
    if wayland {
        read(guard)?;
    } else {
        drop(guard);
    }
    queue.dispatch_pending(state).map_err(|err| err.to_string())?;
    Ok(if input { stdin.read() } else { Vec::new() })
}

/// Prints one JSON line on stdout and flushes it, so the harness sees it at once.
pub fn emit(value: serde_json::Value) {
    use std::io::Write;
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{value}");
    let _ = out.flush();
}

/// The value after `--name` in `args`, if any.
pub fn arg_value<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter()
        .position(|arg| arg == name)
        .and_then(|i| args.get(i + 1))
        .map(String::as_str)
}

/// The `n` values after `--name` (a flag with several, as `--split A B`), if all are there.
pub fn arg_values<'a>(args: &'a [String], name: &str, n: usize) -> Option<Vec<&'a str>> {
    let at = args.iter().position(|arg| arg == name)?;
    let values = args.get(at + 1..at + 1 + n)?;
    Some(values.iter().map(String::as_str).collect())
}

/// The value of a flag whose value is optional (`--kde-blur [REGION]`): `None` when the flag is
/// absent, `Some("")` when it has no value (it is last, or another flag follows).
pub fn optional_value<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    let at = args.iter().position(|arg| arg == name)?;
    Some(
        args.get(at + 1)
            .map(String::as_str)
            .filter(|value| !value.starts_with("--"))
            .unwrap_or(""),
    )
}

/// Whether the flag `--name` is in `args`.
pub fn has_flag(args: &[String], name: &str) -> bool {
    args.iter().any(|arg| arg == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn solid_pixels_read_back() {
        for format in [wl_shm::Format::Xrgb8888, wl_shm::Format::Abgr8888] {
            let bytes = solid(format, 2, 1, [0x12, 0x34, 0x56]);
            assert_eq!(
                to_rgb(format, &bytes, 2, 1, 8).unwrap(),
                [0x12, 0x34, 0x56, 0x12, 0x34, 0x56]
            );
        }
        let deep = solid(wl_shm::Format::Xrgb2101010, 1, 1, [1023, 512, 0]);
        assert_eq!(
            to_rgb(wl_shm::Format::Xrgb2101010, &deep, 1, 1, 4).unwrap(),
            [255, 128, 0]
        );
        // Rows are read with their stride.
        let padded = [1, 2, 3, 0, 9, 9, 9, 9, 4, 5, 6, 0, 9, 9, 9, 9];
        assert_eq!(
            to_rgb(wl_shm::Format::Xrgb8888, &padded, 1, 2, 8).unwrap(),
            [3, 2, 1, 6, 5, 4]
        );
    }

    #[test]
    fn alpha_is_premultiplied() {
        assert_eq!(parse_alpha("0.5"), Ok(128));
        assert_eq!(parse_alpha("0"), Ok(0));
        assert_eq!(parse_alpha("1"), Ok(255));
        assert!(parse_alpha("1.5").is_err());
        assert!(parse_alpha("half").is_err());
        // Little-endian Argb8888 bytes are B, G, R, A; the colour is scaled by the alpha.
        assert_eq!(argb_pixel([200, 100, 50], 255), [50, 100, 200, 255]);
        assert_eq!(argb_pixel([200, 100, 50], 128), [25, 50, 100, 128]);
        assert_eq!(argb_pixel([200, 100, 50], 0), [0, 0, 0, 0]);
        assert_eq!(argb_pixel([255, 255, 255], 128), [128, 128, 128, 128]);
        // Opaque, it is the pixel `solid` makes.
        assert_eq!(
            tinted(2, 1, [1u8, 2, 3], None, None),
            solid(wl_shm::Format::Xrgb8888, 2, 1, [1u8, 2, 3].map(u16::from))
        );
        assert_eq!(tinted_format(None), wl_shm::Format::Xrgb8888);
        assert_eq!(tinted_format(Some(10)), wl_shm::Format::Argb8888);
    }

    #[test]
    fn split_halves_meet_in_the_middle() {
        let bytes = tinted(5, 2, [255, 0, 0], Some([0, 0, 255]), Some(128));
        let rgb = to_rgb(wl_shm::Format::Argb8888, &bytes, 5, 2, 20).unwrap();
        // Columns 0 and 1 are left (x < 5 / 2), 2 to 4 right; both rows alike.
        let pixels: Vec<&[u8]> = rgb.chunks(3).collect();
        for row in pixels.chunks(5) {
            assert_eq!(row[1], [128, 0, 0]);
            assert_eq!(row[2], [0, 0, 128]);
        }
        assert_eq!(bytes[3], 128);
        let even = tinted(4, 1, [9, 9, 9], Some([1, 1, 1]), None);
        assert_eq!(&even[4..8], [9, 9, 9, 255]);
        assert_eq!(&even[8..12], [1, 1, 1, 255]);
    }

    #[test]
    fn regions_parse() {
        assert_eq!(parse_rects("10,20,30,40"), Ok(vec![(10, 20, 30, 40)]));
        assert_eq!(parse_rects("0,0,5,5;-3,4,6,7"), Ok(vec![(0, 0, 5, 5), (-3, 4, 6, 7)]));
        for bad in ["", "1,2,3", "1,2,3,4,5", "0,0,0,5", "0,0,5,-1", "a,b,c,d", "1,2,3,4;"] {
            assert!(parse_rects(bad).is_err(), "{bad:?}");
        }
        assert_eq!(BgEffect::parse("null"), Ok(BgEffect::Null));
        assert_eq!(BgEffect::parse("destroy"), Ok(BgEffect::Destroy));
        assert_eq!(BgEffect::parse("1,2,3,4"), Ok(BgEffect::Set(vec![(1, 2, 3, 4)])));
        assert!(BgEffect::parse("").is_err());
        assert_eq!(KdeBlur::parse(""), Ok(KdeBlur::Set(None)));
        assert_eq!(KdeBlur::parse("off"), Ok(KdeBlur::Off));
        assert_eq!(KdeBlur::parse("1,2,3,4"), Ok(KdeBlur::Set(Some(vec![(1, 2, 3, 4)]))));
        assert!(KdeBlur::parse("nonsense").is_err());
    }

    #[test]
    fn capabilities_report_blur() {
        assert_eq!(capabilities_json(1)["blur"], true);
        assert_eq!(capabilities_json(0)["blur"], false);
        assert_eq!(capabilities_json(1)["flags"], 1);
    }

    #[test]
    fn multi_value_flags() {
        let args: Vec<String> = ["--split", "ff0000", "0000ff", "--kde-blur", "--alpha", "0.5", "--x"]
            .map(String::from)
            .to_vec();
        assert_eq!(arg_values(&args, "--split", 2), Some(vec!["ff0000", "0000ff"]));
        assert_eq!(arg_values(&args, "--x", 1), None);
        assert_eq!(arg_values(&args, "--nope", 1), None);
        assert_eq!(optional_value(&args, "--kde-blur"), Some(""));
        assert_eq!(optional_value(&args, "--alpha"), Some("0.5"));
        assert_eq!(optional_value(&args, "--x"), Some(""));
        assert_eq!(optional_value(&args, "--nope"), None);
    }

    #[test]
    fn arguments_parse() {
        assert_eq!(parse_colour("#ff8000"), Ok([255, 128, 0]));
        assert_eq!(parse_colour("00ff00"), Ok([0, 255, 0]));
        assert!(parse_colour("fff").is_err());
        assert_eq!(parse_size("640x480"), Ok((640, 480)));
        assert!(parse_size("0x5").is_err());
        let args: Vec<String> = ["--app-id", "red", "--fullscreen"].map(String::from).to_vec();
        assert_eq!(arg_value(&args, "--app-id"), Some("red"));
        assert_eq!(arg_value(&args, "--fullscreen"), None);
        assert!(has_flag(&args, "--fullscreen"));
    }
}
