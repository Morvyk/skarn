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

use wayland_client::protocol::{wl_buffer::WlBuffer, wl_shm, wl_shm_pool::WlShmPool};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle};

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
