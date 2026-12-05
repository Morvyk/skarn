//! A private PipeWire daemon for the stream tests, and a consumer that plays a node on it.
//!
//! The daemon is `pipewire` itself with a minimal configuration of the test's own: its socket
//! lives in a temporary directory, so nothing reaches the desktop's PipeWire, its session
//! manager or its devices. It has no session manager either, so the [`Consumer`] links itself
//! to the node it plays (the link factory), as WirePlumber would link a consumer that asked for
//! a node. Tests skip themselves when there is no `pipewire` binary.
//!
//! The consumer runs on a thread of its own with its own PipeWire loop, like an application:
//! it offers the four 8-bit layouts ([`Wants`]: as dma-bufs with the modifiers it takes, the
//! way OBS offers them, and as memfds), takes buffers with the header, damage and transform
//! metadata (and the pointer's, as OBS asks for it, when it wants the pointer), and reports what
//! it sees ([`Seen`]): the formats it negotiated, and every buffer with its metadata and a copy
//! of its pixels (none for a buffer of the pointer alone). It reads a dma-buf through its fd,
//! which works for the stand-in GPU's memfds (`gpu.rs`) and leaves a real GPU's frames without
//! pixels. The test can pause and resume it ([`Consumer::set_active`]), make it slow
//! ([`Consumer::start_slow`]), or have it keep each frame until the next one comes
//! ([`Consumer::start_holding`]).

use std::cell::RefCell;
use std::fs::File;
use std::io::ErrorKind;
use std::mem::size_of;
use std::os::fd::BorrowedFd;
use std::os::unix::fs::FileExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ::pipewire as pw;
use pw::properties::properties;
use pw::spa;
use pw::stream::{StreamFlags, StreamRc, StreamState};
use spa::param::video::VideoInfoRaw;
use spa::pod::deserialize::PodDeserializer;
use spa::pod::serialize::PodSerializer;
use spa::pod::{ChoiceValue, Object, Pod, PodPropFlags, Property, PropertyFlags, Value};
use spa::sys;
use spa::utils::{Choice, ChoiceEnum, ChoiceFlags, Direction, Fraction, Id, Rectangle};

use super::PATIENCE;

/// The daemon's configuration: the native protocol, client nodes (what streams are), the
/// adapter, the link factory and the access module, which grants clients their permissions.
const CONFIG: &str = r#"
context.properties = {
    core.daemon = true
    core.name = skarn-test
    support.dbus = false
    mem.allow-mlock = false
}
context.spa-libs = {
    support.* = support/libspa-support
}
context.modules = [
    { name = libpipewire-module-protocol-native }
    { name = libpipewire-module-metadata }
    { name = libpipewire-module-spa-node-factory }
    { name = libpipewire-module-client-node }
    { name = libpipewire-module-access }
    { name = libpipewire-module-adapter }
    { name = libpipewire-module-link-factory }
]
"#;

/// A `pipewire` daemon of the test's own, stopped when dropped.
pub struct PrivatePipeWire {
    daemon: Child,
    dir: tempfile::TempDir,
    socket: PathBuf,
}

impl PrivatePipeWire {
    /// Starts one, or says why the test is skipped and returns `None`.
    pub fn start() -> Option<PrivatePipeWire> {
        // A socket path must fit sockaddr_un's 108 bytes.
        let mut dir = tempfile::Builder::new().prefix("skarn-pw").tempdir().unwrap();
        if dir.path().as_os_str().len() > 80 {
            dir = tempfile::Builder::new().prefix("skarn-pw").tempdir_in("/tmp").unwrap();
        }
        std::fs::write(dir.path().join("pipewire.conf"), CONFIG).unwrap();
        let daemon = match spawn(dir.path()) {
            Ok(daemon) => daemon,
            Err(err) if err.kind() == ErrorKind::NotFound => {
                eprintln!("skipped: no pipewire binary to run a private daemon");
                return None;
            }
            Err(err) => panic!("cannot start pipewire: {err}"),
        };
        let socket = dir.path().join("skarn-test");
        let mut pipewire = PrivatePipeWire { daemon, dir, socket };
        pipewire.wait_listening();
        Some(pipewire)
    }

    /// Kills the daemon, as a crash would, and starts it again on the same socket.
    pub fn restart(&mut self) {
        self.daemon.kill().unwrap();
        self.daemon.wait().unwrap();
        // The new one finds the old socket unlocked and replaces it.
        self.daemon = spawn(self.dir.path()).unwrap();
        self.wait_listening();
    }

    /// Waits until the daemon listens. A killed daemon leaves its socket file behind, so only a
    /// connection tells.
    fn wait_listening(&mut self) {
        let deadline = Instant::now() + PATIENCE;
        while std::os::unix::net::UnixStream::connect(&self.socket).is_err() {
            if let Some(status) = self.daemon.try_wait().unwrap() {
                panic!("the private pipewire exited with {status}");
            }
            assert!(Instant::now() < deadline, "the private pipewire does not listen");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// The daemon's socket, a `remote.name` that reaches it.
    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// Makes `command` a client of this daemon, the way libpipewire reads the environment.
    pub fn apply(&self, command: &mut Command) {
        command
            .env("PIPEWIRE_RUNTIME_DIR", self.dir.path())
            .env("PIPEWIRE_REMOTE", "skarn-test");
    }
}

impl Drop for PrivatePipeWire {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
    }
}

/// Starts `pipewire` with the configuration in `dir`, its socket there too. It dies with the
/// thread that started it, should the test process crash before it kills it.
fn spawn(dir: &Path) -> std::io::Result<Child> {
    let mut command = Command::new("pipewire");
    command
        .arg("-c")
        .arg(dir.join("pipewire.conf"))
        .env("PIPEWIRE_RUNTIME_DIR", dir)
        .env_remove("PIPEWIRE_REMOTE")
        .env_remove("PIPEWIRE_DEBUG")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: prctl is async-signal-safe, as the child between fork and exec requires.
    unsafe {
        command.pre_exec(|| {
            rustix::process::set_parent_process_death_signal(Some(rustix::process::Signal::KILL)).map_err(Into::into)
        });
    }
    command.spawn()
}

/// What the consumer saw.
#[derive(Clone, Debug, PartialEq)]
pub enum Seen {
    /// The node it plays, by its description, as the registry announced it.
    Node(String),
    /// Its stream reached a state (`Paused`, `Streaming`, `Error(…)`, …).
    State(String),
    /// A dma-buf format whose modifier the producer is still to choose, among these.
    Unfixed(Vec<u64>),
    /// The format was fixed.
    Format(Format),
    Frame(Received),
}

/// A format the consumer negotiated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Format {
    /// The SPA video format.
    pub video: u32,
    pub size: (u32, u32),
    pub framerate: (u32, u32),
    pub max_framerate: (u32, u32),
    /// The dma-buf modifier; `None` for memfds.
    pub modifier: Option<u64>,
}

/// What the consumer offers.
#[derive(Clone, Debug)]
pub struct Wants {
    /// The most frames a second it asks for.
    pub max_fps: u32,
    /// The dma-buf modifiers it takes, its preferred first; none takes no dma-bufs.
    pub modifiers: Vec<u64>,
    /// Whether it takes memfds too, after the dma-bufs.
    pub shm: bool,
    /// Whether it asks for the pointer's metadata (the Metadata cursor mode).
    pub cursor: bool,
    /// How many buffers it takes, when it says: most consumers leave that to the producer.
    pub buffers: Option<i32>,
}

impl Wants {
    /// memfds only, as the consumers of applications without dma-buf support.
    pub fn shm(max_fps: u32) -> Self {
        Wants {
            max_fps,
            modifiers: Vec::new(),
            shm: true,
            cursor: false,
            buffers: None,
        }
    }

    /// dma-bufs with `modifiers`, and memfds if `shm`.
    pub fn dmabuf(max_fps: u32, modifiers: &[u64], shm: bool) -> Self {
        Wants {
            max_fps,
            modifiers: modifiers.to_vec(),
            shm,
            cursor: false,
            buffers: None,
        }
    }
}

/// The pointer as a buffer's cursor metadata has it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pointer {
    /// 0: no pointer over the source.
    pub id: u32,
    pub position: (i32, i32),
    pub hotspot: (i32, i32),
    /// The image, when the buffer carries one.
    pub bitmap: Option<PointerBitmap>,
    /// The size of the metadata the buffers have.
    pub meta_size: u32,
}

/// A pointer image as a buffer's cursor metadata has it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PointerBitmap {
    /// The SPA video format.
    pub format: u32,
    pub size: (u32, u32),
    pub stride: i32,
    /// `0xAARRGGBB` per pixel, row after row, read as BGRA.
    pub pixels: Vec<u32>,
}

/// One buffer the consumer got: a frame, or the pointer alone.
#[derive(Clone, Debug, PartialEq)]
pub struct Received {
    pub seq: u64,
    /// Nanoseconds.
    pub pts: i64,
    /// `x, y, width, height`, up to the end marker.
    pub damage: Vec<(i32, i32, u32, u32)>,
    pub transform: Option<u32>,
    /// The first data's type: memfd or dma-buf.
    pub data_type: u32,
    /// The first data's flags.
    pub data_flags: u32,
    pub offset: u32,
    pub stride: i32,
    /// The first chunk's size (0: the pointer alone) and flags.
    pub chunk_size: u32,
    pub chunk_flags: i32,
    pub format: Format,
    /// The frame as `0xRRGGBB` per pixel, row after row; none for the pointer alone.
    pub pixels: Vec<u32>,
    /// The pointer, when the buffers carry it.
    pub pointer: Option<Pointer>,
}

/// A consumer of one node of a [`PrivatePipeWire`], on its own thread. Dropped, it
/// disconnects.
pub struct Consumer {
    seen: mpsc::Receiver<Seen>,
    commands: pw::channel::Sender<Order>,
    thread: Option<JoinHandle<()>>,
}

/// How a consumer treats its buffers.
#[derive(Clone, Copy, Debug, Default)]
struct Habits {
    /// How long every `process` takes.
    delay: Duration,
    /// It keeps each frame's buffer until the next frame comes, as a GStreamer sink that shows
    /// the last frame does.
    hold: bool,
}

/// What the test tells the consumer's thread.
enum Order {
    /// Sets its stream active or inactive.
    Activate(bool),
    Quit,
}

impl Consumer {
    /// Plays node `node` of `pipewire` in memfds, asking for at most `max_fps` frames a second.
    pub fn start(pipewire: &PrivatePipeWire, node: u32, max_fps: u32) -> Consumer {
        Consumer::start_with(pipewire, node, Wants::shm(max_fps))
    }

    /// Plays node `node` of `pipewire` as `wants` says.
    pub fn start_with(pipewire: &PrivatePipeWire, node: u32, wants: Wants) -> Consumer {
        Consumer::spawn(pipewire, node, wants, Habits::default())
    }

    /// Plays node `node` of `pipewire` in memfds, asking for at most `max_fps` frames a second,
    /// as an application whose every `process` takes `delay` (OBS waiting for its graphics lock,
    /// a browser importing a large frame). It then takes every buffer that came meanwhile and
    /// keeps the newest, as those do.
    pub fn start_slow(pipewire: &PrivatePipeWire, node: u32, max_fps: u32, delay: Duration) -> Consumer {
        let habits = Habits {
            delay,
            ..Habits::default()
        };
        Consumer::spawn(pipewire, node, Wants::shm(max_fps), habits)
    }

    /// Plays node `node` of `pipewire` in memfds, asking for at most `max_fps` frames a second,
    /// and keeps each frame's buffer until the next frame comes, as a GStreamer pipeline whose
    /// sink shows the last frame does: while the source is idle, nothing goes back.
    pub fn start_holding(pipewire: &PrivatePipeWire, node: u32, max_fps: u32) -> Consumer {
        let habits = Habits {
            hold: true,
            ..Habits::default()
        };
        Consumer::spawn(pipewire, node, Wants::shm(max_fps), habits)
    }

    fn spawn(pipewire: &PrivatePipeWire, node: u32, wants: Wants, habits: Habits) -> Consumer {
        let socket = pipewire.socket().to_str().unwrap().to_owned();
        let (seen_tx, seen) = mpsc::channel();
        let (commands, commands_rx) = pw::channel::channel();
        let thread = std::thread::Builder::new()
            .name("pw-consumer".into())
            .spawn(move || consume(&socket, node, &wants, habits, seen_tx, commands_rx))
            .unwrap();
        Consumer {
            seen,
            commands,
            thread: Some(thread),
        }
    }

    /// Makes the consumer's stream inactive, or active again, as OBS does with the sources of a
    /// scene it switches away from and back to. PipeWire pauses the node it plays while no
    /// consumer runs it.
    pub fn set_active(&self, active: bool) {
        let _ = self.commands.send(Order::Activate(active));
    }

    /// The next thing the consumer saw, failing the test after [`PATIENCE`].
    pub fn next(&self) -> Seen {
        self.seen.recv_timeout(PATIENCE).expect("the consumer saw nothing more")
    }

    /// The description of the node it plays (`node.description`), which the registry announces
    /// before the consumer is linked to it. Skips what comes before.
    pub fn description(&self) -> String {
        loop {
            if let Seen::Node(description) = self.next() {
                return description;
            }
        }
    }

    /// Skips what comes before the next format.
    pub fn format(&self) -> Format {
        loop {
            if let Seen::Format(format) = self.next() {
                return format;
            }
        }
    }

    /// Skips what comes before the next frame.
    pub fn frame(&self) -> Received {
        loop {
            if let Seen::Frame(frame) = self.next() {
                return frame;
            }
        }
    }

    /// Skips what comes before the stream reaches a state that starts with `state`.
    pub fn state(&self, state: &str) {
        loop {
            if let Seen::State(reached) = self.next() {
                if reached.starts_with(state) {
                    return;
                }
            }
        }
    }

    /// Whatever the consumer saw within `wait`, without failing.
    pub fn seen_within(&self, wait: Duration) -> Vec<Seen> {
        let deadline = Instant::now() + wait;
        let mut seen = Vec::new();
        while let Ok(item) = self
            .seen
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            seen.push(item);
        }
        seen
    }
}

impl Drop for Consumer {
    fn drop(&mut self) {
        let _ = self.commands.send(Order::Quit);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// What the consumer's callbacks keep.
struct ConsumerData {
    seen: mpsc::Sender<Seen>,
    linker: Rc<RefCell<Linker>>,
    format: Option<Format>,
    /// It asks for the pointer.
    cursor: bool,
    /// How many buffers it takes, when it says.
    buffers: Option<i32>,
    habits: Habits,
    /// The buffer of the last frame, kept while `habits.hold`.
    held: Option<*mut pw::sys::pw_buffer>,
}

/// Links the target's output port to the consumer's input port once both exist, as a session
/// manager would. The link factory wants the ports, which the registry names.
struct Linker {
    core: pw::core::CoreRc,
    target: u32,
    /// The consumer's node, once it has one.
    own: Option<u32>,
    /// `(node, output?, port)` of every port.
    ports: Vec<(u32, bool, u32)>,
    link: Option<pw::link::Link>,
}

impl Linker {
    fn port(&self, node: u32, output: bool) -> Option<u32> {
        self.ports
            .iter()
            .find(|(of, out, _)| *of == node && *out == output)
            .map(|(_, _, port)| *port)
    }

    fn try_link(&mut self) {
        if self.link.is_some() {
            return;
        }
        let Some(own) = self.own else {
            return;
        };
        let (Some(output), Some(input)) = (self.port(self.target, true), self.port(own, false)) else {
            return;
        };
        let link = self.core.create_object::<pw::link::Link>(
            "link-factory",
            &properties! {
                "link.output.node" => self.target.to_string(),
                "link.output.port" => output.to_string(),
                "link.input.node" => own.to_string(),
                "link.input.port" => input.to_string(),
                "object.linger" => "false",
            },
        );
        self.link = Some(link.expect("the link factory makes the link"));
    }
}

fn serialize(object: Object) -> Vec<u8> {
    PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &Value::Object(object))
        .unwrap()
        .0
        .into_inner()
}

fn property(key: u32, value: Value) -> Property {
    Property::new(key, value)
}

/// The consumer's offer: any 8-bit layout of any size, any frame rate up to `max_fps`, as
/// dma-bufs with the modifiers it takes (the producer to choose among them), then as memfds.
fn enum_formats(wants: &Wants) -> Vec<Vec<u8>> {
    let mut formats = Vec::new();
    if let Some(first) = wants.modifiers.first() {
        let mut object = enum_format(wants.max_fps);
        object.properties.push(Property {
            key: sys::SPA_FORMAT_VIDEO_modifier,
            flags: PropertyFlags::MANDATORY | PropertyFlags::DONT_FIXATE,
            value: Value::Choice(ChoiceValue::Long(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Enum {
                    default: *first as i64,
                    alternatives: wants.modifiers.iter().map(|modifier| *modifier as i64).collect(),
                },
            ))),
        });
        formats.push(serialize(object));
    }
    if wants.shm {
        formats.push(serialize(enum_format(wants.max_fps)));
    }
    formats
}

/// Any 8-bit layout of any size, any frame rate up to `max_fps`.
fn enum_format(max_fps: u32) -> Object {
    let videos = [
        sys::SPA_VIDEO_FORMAT_BGRx,
        sys::SPA_VIDEO_FORMAT_BGRA,
        sys::SPA_VIDEO_FORMAT_RGBx,
        sys::SPA_VIDEO_FORMAT_RGBA,
    ];
    let fraction = |num| Fraction { num, denom: 1 };
    Object {
        type_: sys::SPA_TYPE_OBJECT_Format,
        id: sys::SPA_PARAM_EnumFormat,
        properties: vec![
            property(sys::SPA_FORMAT_mediaType, Value::Id(Id(sys::SPA_MEDIA_TYPE_video))),
            property(sys::SPA_FORMAT_mediaSubtype, Value::Id(Id(sys::SPA_MEDIA_SUBTYPE_raw))),
            property(
                sys::SPA_FORMAT_VIDEO_format,
                Value::Choice(ChoiceValue::Id(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Enum {
                        default: Id(videos[0]),
                        alternatives: videos.map(Id).to_vec(),
                    },
                ))),
            ),
            property(
                sys::SPA_FORMAT_VIDEO_size,
                Value::Choice(ChoiceValue::Rectangle(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Range {
                        default: Rectangle { width: 64, height: 64 },
                        min: Rectangle { width: 1, height: 1 },
                        max: Rectangle {
                            width: 8192,
                            height: 8192,
                        },
                    },
                ))),
            ),
            property(
                sys::SPA_FORMAT_VIDEO_framerate,
                Value::Choice(ChoiceValue::Fraction(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Range {
                        default: Fraction { num: 0, denom: 1 },
                        min: Fraction { num: 0, denom: 1 },
                        max: fraction(1000),
                    },
                ))),
            ),
            property(
                sys::SPA_FORMAT_VIDEO_maxFramerate,
                Value::Choice(ChoiceValue::Fraction(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Range {
                        default: fraction(max_fps),
                        min: fraction(1),
                        max: fraction(max_fps),
                    },
                ))),
            ),
        ],
    }
}

/// What the consumer asks of the buffers once a format is chosen: dma-bufs for a format with a
/// modifier, else memfds, `count` of them when it says, and the header, damage and transform
/// metadata; with `cursor` the pointer's too, as OBS asks for it: from 1 × 1 to 1024 × 1024
/// pixels, 64 × 64 preferred.
fn buffer_params(dmabuf: bool, cursor: bool, count: Option<i32>) -> Vec<Vec<u8>> {
    let data_type = if dmabuf {
        sys::SPA_DATA_DmaBuf
    } else {
        sys::SPA_DATA_MemFd
    };
    let meta = |type_: u32, size: Value| {
        serialize(Object {
            type_: sys::SPA_TYPE_OBJECT_ParamMeta,
            id: sys::SPA_PARAM_Meta,
            properties: vec![
                property(sys::SPA_PARAM_META_type, Value::Id(Id(type_))),
                property(sys::SPA_PARAM_META_size, size),
            ],
        })
    };
    let region = size_of::<sys::spa_meta_region>() as i32;
    let mut buffers = vec![property(
        sys::SPA_PARAM_BUFFERS_dataType,
        Value::Choice(ChoiceValue::Int(Choice(
            ChoiceFlags::empty(),
            ChoiceEnum::Flags {
                default: 1 << data_type,
                flags: vec![1 << data_type],
            },
        ))),
    )];
    if let Some(count) = count {
        buffers.insert(0, property(sys::SPA_PARAM_BUFFERS_buffers, Value::Int(count)));
    }
    let mut params = vec![
        serialize(Object {
            type_: sys::SPA_TYPE_OBJECT_ParamBuffers,
            id: sys::SPA_PARAM_Buffers,
            properties: buffers,
        }),
        meta(
            sys::SPA_META_Header,
            Value::Int(size_of::<sys::spa_meta_header>() as i32),
        ),
        meta(
            sys::SPA_META_VideoDamage,
            Value::Choice(ChoiceValue::Int(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Range {
                    default: 16 * region,
                    min: region,
                    max: 16 * region,
                },
            ))),
        ),
        meta(
            sys::SPA_META_VideoTransform,
            Value::Int(size_of::<sys::spa_meta_videotransform>() as i32),
        ),
    ];
    if cursor {
        let size = |side: i32| {
            (size_of::<sys::spa_meta_cursor>() + size_of::<sys::spa_meta_bitmap>()) as i32 + side * side * 4
        };
        params.push(meta(
            sys::SPA_META_Cursor,
            Value::Choice(ChoiceValue::Int(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Range {
                    default: size(64),
                    min: size(1),
                    max: size(1024),
                },
            ))),
        ));
    }
    params
}

/// The pointer in the cursor metadata of `spa_buffer`, if it has any.
///
/// # Safety
///
/// `spa_buffer` must be a buffer the consumer dequeued.
unsafe fn read_pointer(spa_buffer: *mut sys::spa_buffer) -> Option<Pointer> {
    unsafe {
        let meta = sys::spa_buffer_find_meta(spa_buffer, sys::SPA_META_Cursor).as_ref()?;
        let bytes = std::slice::from_raw_parts(meta.data.cast::<u8>(), meta.size as usize);
        let cursor = bytes.as_ptr().cast::<sys::spa_meta_cursor>().read_unaligned();
        let bitmap = (cursor.id != 0 && cursor.bitmap_offset != 0).then(|| {
            let rest = &bytes[cursor.bitmap_offset as usize..];
            let bitmap = rest.as_ptr().cast::<sys::spa_meta_bitmap>().read_unaligned();
            let data = &rest[bitmap.offset as usize..];
            let mut pixels = Vec::new();
            for row in 0..bitmap.size.height as usize {
                let line = &data[row * bitmap.stride as usize..];
                for pixel in line[..bitmap.size.width as usize * 4].chunks_exact(4) {
                    pixels.push(u32::from_le_bytes([pixel[0], pixel[1], pixel[2], pixel[3]]));
                }
            }
            PointerBitmap {
                format: bitmap.format,
                size: (bitmap.size.width, bitmap.size.height),
                stride: bitmap.stride,
                pixels,
            }
        });
        Some(Pointer {
            id: cursor.id,
            position: (cursor.position.x, cursor.position.y),
            hotspot: (cursor.hotspot.x, cursor.hotspot.y),
            bitmap,
            meta_size: meta.size,
        })
    }
}

fn pods(params: &[Vec<u8>]) -> Vec<&Pod> {
    params.iter().map(|bytes| Pod::from_bytes(bytes).unwrap()).collect()
}

/// The modifier of a format: none, the modifiers still to choose from (`Err`), or the one chosen.
fn modifier(pod: &Pod) -> Option<Result<u64, Vec<u64>>> {
    let prop = pod.as_object().unwrap().find_prop(Id(sys::SPA_FORMAT_VIDEO_modifier))?;
    let (_, value) = PodDeserializer::deserialize_any_from(prop.value().as_bytes()).unwrap();
    let modifiers: Vec<u64> = match value {
        Value::Long(modifier) | Value::Choice(ChoiceValue::Long(Choice(_, ChoiceEnum::None(modifier)))) => {
            vec![modifier as u64]
        }
        Value::Choice(ChoiceValue::Long(Choice(_, ChoiceEnum::Enum { default, alternatives }))) => {
            std::iter::once(default)
                .chain(alternatives)
                .map(|modifier| modifier as u64)
                .collect()
        }
        other => panic!("a modifier of {other:?}"),
    };
    Some(match modifiers[..] {
        [modifier] if !prop.flags().contains(PodPropFlags::DONT_FIXATE) => Ok(modifier),
        _ => Err(modifiers),
    })
}

/// Where red, green and blue sit in a pixel of SPA format `video`.
fn rgb_offsets(video: u32) -> [usize; 3] {
    match video {
        sys::SPA_VIDEO_FORMAT_BGRx | sys::SPA_VIDEO_FORMAT_BGRA => [2, 1, 0],
        _ => [0, 1, 2],
    }
}

/// Reads the frame in `buffer`.
///
/// # Safety
///
/// `buffer` must be a buffer the consumer dequeued, mapped.
unsafe fn read(buffer: *mut pw::sys::pw_buffer, format: Format) -> Received {
    unsafe {
        let spa_buffer = (*buffer).buffer;
        let header =
            sys::spa_buffer_find_meta_data(spa_buffer, sys::SPA_META_Header, size_of::<sys::spa_meta_header>())
                .cast::<sys::spa_meta_header>()
                .as_ref()
                .copied();
        let transform = sys::spa_buffer_find_meta_data(
            spa_buffer,
            sys::SPA_META_VideoTransform,
            size_of::<sys::spa_meta_videotransform>(),
        )
        .cast::<sys::spa_meta_videotransform>()
        .as_ref()
        .map(|transform| transform.transform);
        let mut damage = Vec::new();
        if let Some(meta) = sys::spa_buffer_find_meta(spa_buffer, sys::SPA_META_VideoDamage).as_ref() {
            let regions = meta.data.cast::<sys::spa_meta_region>();
            for index in 0..meta.size as usize / size_of::<sys::spa_meta_region>() {
                let region = regions.add(index).read_unaligned().region;
                if region.size.width == 0 || region.size.height == 0 {
                    break;
                }
                damage.push((
                    region.position.x,
                    region.position.y,
                    region.size.width,
                    region.size.height,
                ));
            }
        }
        let data = &*(*spa_buffer).datas;
        let chunk = *data.chunk;
        let (width, height) = format.size;
        let [red, green, blue] = rgb_offsets(format.video);
        let mut pixels = Vec::new();
        let bytes = if !data.data.is_null() {
            Some(
                std::slice::from_raw_parts(data.data.cast::<u8>().add(chunk.offset as usize), chunk.size as usize)
                    .to_vec(),
            )
        } else if data.type_ == sys::SPA_DATA_DmaBuf && data.fd >= 0 {
            // A dma-buf of the stand-in GPU is a memfd; a real one reads nothing.
            let file = File::from(BorrowedFd::borrow_raw(data.fd as i32).try_clone_to_owned().unwrap());
            let mut bytes = vec![0; chunk.size as usize];
            file.read_exact_at(&mut bytes, u64::from(chunk.offset))
                .ok()
                .map(|()| bytes)
        } else {
            None
        };
        for row in bytes
            .iter()
            .flat_map(|bytes| bytes.chunks(chunk.stride as usize))
            .take(height as usize)
        {
            for pixel in row[..width as usize * 4].chunks_exact(4) {
                pixels.push(u32::from_be_bytes([0, pixel[red], pixel[green], pixel[blue]]));
            }
        }
        Received {
            seq: header.map_or(u64::MAX, |header| header.seq),
            pts: header.map_or(-1, |header| header.pts),
            damage,
            transform,
            data_type: data.type_,
            data_flags: data.flags,
            offset: chunk.offset,
            stride: chunk.stride,
            chunk_size: chunk.size,
            chunk_flags: chunk.flags,
            format,
            pixels,
            pointer: read_pointer(spa_buffer),
        }
    }
}

/// The consumer's thread: plays `target` until told to quit, treating the buffers as `habits`
/// says.
fn consume(
    socket: &str,
    target: u32,
    wants: &Wants,
    habits: Habits,
    seen: mpsc::Sender<Seen>,
    commands: pw::channel::Receiver<Order>,
) {
    let delay = habits.delay;
    let mainloop = pw::main_loop::MainLoopRc::new(None).unwrap();
    let context = pw::context::ContextRc::new(&mainloop, None).unwrap();
    let core = context
        .connect_rc(Some(properties! {
            *pw::keys::REMOTE_NAME => socket,
        }))
        .unwrap();
    let stream = StreamRc::new(
        core.clone(),
        "skarn-test-consumer",
        properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        },
    )
    .unwrap();
    let linker = Rc::new(RefCell::new(Linker {
        core: core.clone(),
        target,
        own: None,
        ports: Vec::new(),
        link: None,
    }));
    let registry = core.get_registry_rc().unwrap();
    let _registry_listener = registry
        .add_listener_local()
        .global({
            let linker = linker.clone();
            let seen = seen.clone();
            move |global| {
                if global.type_ == pw::types::ObjectType::Node && global.id == target {
                    let description = global.props.and_then(|props| props.get("node.description"));
                    let _ = seen.send(Seen::Node(description.unwrap_or_default().to_owned()));
                    return;
                }
                let Some(props) = global.props.filter(|_| global.type_ == pw::types::ObjectType::Port) else {
                    return;
                };
                let node = props.get("node.id").and_then(|node| node.parse().ok());
                let output = props.get("port.direction") == Some("out");
                if let Some(node) = node {
                    let mut linker = linker.borrow_mut();
                    linker.ports.push((node, output, global.id));
                    linker.try_link();
                }
            }
        })
        .register();
    let data = ConsumerData {
        seen,
        linker,
        format: None,
        cursor: wants.cursor,
        buffers: wants.buffers,
        habits,
        held: None,
    };
    let _listener = stream
        .add_local_listener_with_user_data(data)
        .state_changed(|stream, data, _old, new| {
            let _ = data.seen.send(Seen::State(format!("{new:?}")));
            if matches!(new, StreamState::Paused) {
                let mut linker = data.linker.borrow_mut();
                linker.own.get_or_insert(stream.node_id());
                linker.try_link();
            }
        })
        .param_changed(|stream, data, id, pod| {
            let Some(pod) = pod.filter(|_| id == sys::SPA_PARAM_Format) else {
                return;
            };
            // The buffers go with the format.
            data.held = None;
            let mut info = VideoInfoRaw::new();
            info.parse(pod).unwrap();
            let (size, rate, max) = (info.size(), info.framerate(), info.max_framerate());
            let modifier = modifier(pod);
            // Asked for either way, as OBS does: the producer sets its own only once it chose.
            let params = buffer_params(modifier.is_some(), data.cursor, data.buffers);
            if let Some(Err(candidates)) = modifier {
                data.format = None;
                let _ = data.seen.send(Seen::Unfixed(candidates));
            } else {
                let format = Format {
                    video: info.format().as_raw(),
                    size: (size.width, size.height),
                    framerate: (rate.num, rate.denom),
                    max_framerate: (max.num, max.denom),
                    modifier: modifier.map(Result::unwrap),
                };
                data.format = Some(format);
                let _ = data.seen.send(Seen::Format(format));
            }
            stream.update_params(&mut pods(&params)).unwrap();
        })
        .process(move |stream, data| {
            if !delay.is_zero() {
                std::thread::sleep(delay);
            }
            // SAFETY: the consumer's own stream; the buffers go back right after, or, one held,
            // with the next frame (PipeWire takes them all back when the format changes, which
            // forgets the held one).
            unsafe {
                let mut buffer = stream.dequeue_raw_buffer();
                if buffer.is_null() {
                    return;
                }
                // A slow consumer takes whatever came meanwhile and keeps the newest.
                while !delay.is_zero() {
                    let newer = stream.dequeue_raw_buffer();
                    if newer.is_null() {
                        break;
                    }
                    stream.queue_raw_buffer(buffer);
                    buffer = newer;
                }
                let received = data.format.map(|format| read(buffer, format));
                // A buffer of the pointer alone is no frame to keep.
                let frame = received.as_ref().is_some_and(|received| received.chunk_size > 0);
                if data.habits.hold && frame {
                    if let Some(previous) = data.held.replace(buffer) {
                        stream.queue_raw_buffer(previous);
                    }
                } else {
                    stream.queue_raw_buffer(buffer);
                }
                if let Some(received) = received {
                    let _ = data.seen.send(Seen::Frame(received));
                }
            }
        })
        .register()
        .unwrap();
    let formats = enum_formats(wants);
    stream
        .connect(Direction::Input, None, StreamFlags::MAP_BUFFERS, &mut pods(&formats))
        .unwrap();
    let quit_loop = Rc::new(RefCell::new(Some(mainloop.clone())));
    let activated = stream.clone();
    let _commands = commands.attach(mainloop.loop_(), move |command| match command {
        Order::Activate(active) => activated.set_active(active).unwrap(),
        Order::Quit => {
            if let Some(mainloop) = quit_loop.borrow_mut().take() {
                mainloop.quit();
            }
        }
    });
    mainloop.run();
    let _ = stream.disconnect();
}
