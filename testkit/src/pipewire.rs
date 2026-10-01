//! A private PipeWire daemon with the audio objects the panel's mixer reads (04 §2.6.3), and a
//! client that plays silence into one of its sinks.
//!
//! The daemon is `pipewire` itself with a configuration of the test's own, adapted from the
//! portal's (`portal/tests/common/pipewire.rs`): its socket lives in a directory of the test's
//! (a temporary one, or a session's runtime directory as `pipewire-0`, so a helper started there
//! finds it by default), and it has no session manager, no devices and no D-Bus. Its
//! `context.objects` make a dummy driver, two null sinks (`test-sink-a` "Test Sink A" and
//! `test-sink-b` "Test Sink B", stereo `Audio/Sink`), a virtual source (`test-mic`,
//! `Audio/Source/Virtual`) and the `default` metadata with `default.audio.sink =
//! {"name":"test-sink-a"}`, as WirePlumber would write it. With no session manager to set their
//! port configuration, the adapters configure themselves (`adapter.auto-port-config`, DSP ports
//! per channel), the test stream's included, so there are ports to link. Device profiles and
//! routes need a real `Device` and are not faked.
//!
//! [`TestStream`] is a pipewire-rs client on a thread of its own: a playback stream carrying
//! `application.name`, `application.process.id` and `target.object` (the first two on its client
//! as well, where a mixer resolves a stream's application, 00 A29), which links itself to the
//! sink's ports channel by channel with the link factory, as a session manager would link it.
//!
//! Tests skip themselves (`SKIP: pipewire not installed`) when there is no `pipewire` binary.

use std::cell::RefCell;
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
use spa::pod::Pod;

use crate::bus::{die_with_parent, short_tempdir, which};
use crate::{PATIENCE, Skip};

/// The sinks, the source and the default sink, by `node.name`.
pub const SINK_A: &str = "test-sink-a";
pub const SINK_B: &str = "test-sink-b";
pub const MIC: &str = "test-mic";

/// The test stream's channels (FL, FR), as the sinks have.
const CHANNELS: usize = 2;

/// The socket name a client finds by default in its runtime directory.
pub const DEFAULT_NAME: &str = "pipewire-0";

/// The daemon's configuration, `{name}` being its socket's name: the native protocol, client
/// nodes (what streams are), the adapter, the link factory, the access module (which grants
/// clients their permissions), metadata, and the audio objects.
const CONFIG: &str = r#"
context.properties = {
    core.daemon = true
    core.name = {name}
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
context.objects = [
    { factory = spa-node-factory
      args = { factory.name = support.node.driver node.name = Dummy-Driver
               node.group = pipewire.dummy priority.driver = 20000 } }
    { factory = adapter
      args = { factory.name = support.null-audio-sink node.name = test-sink-a
               node.description = "Test Sink A" media.class = Audio/Sink
               audio.position = [ FL FR ] monitor.channel-volumes = true
               adapter.auto-port-config = { mode = dsp monitor = true position = preserve } } }
    { factory = adapter
      args = { factory.name = support.null-audio-sink node.name = test-sink-b
               node.description = "Test Sink B" media.class = Audio/Sink
               audio.position = [ FL FR ] monitor.channel-volumes = true
               adapter.auto-port-config = { mode = dsp monitor = true position = preserve } } }
    { factory = adapter
      args = { factory.name = support.null-audio-sink node.name = test-mic
               node.description = "Test Mic" media.class = Audio/Source/Virtual
               audio.position = [ FL FR ]
               adapter.auto-port-config = { mode = dsp position = preserve } } }
    { factory = metadata
      args = { metadata.name = default
               metadata.values = [
                   { key = default.audio.sink type = "Spa:String:JSON" value = { "name": "test-sink-a" } }
               ] } }
]
"#;

/// A `pipewire` daemon of the test's own, stopped when dropped.
pub struct PrivatePipeWire {
    daemon: Child,
    dir: PathBuf,
    name: String,
    _temp: Option<tempfile::TempDir>,
}

impl PrivatePipeWire {
    /// Starts one in a temporary directory. Skips when `pipewire` is not installed.
    pub fn start() -> Result<PrivatePipeWire, Skip> {
        let temp = short_tempdir("skarn-pw");
        let dir = temp.path().to_owned();
        let mut pipewire = PrivatePipeWire::launch(&dir, DEFAULT_NAME)?;
        pipewire._temp = Some(temp);
        Ok(pipewire)
    }

    /// Starts one whose socket is `dir/name`: a session's runtime directory and `pipewire-0`
    /// make it the default daemon of every process of the session. Its configuration goes in
    /// `dir` too.
    pub fn start_in(dir: &Path, name: &str) -> Result<PrivatePipeWire, Skip> {
        PrivatePipeWire::launch(dir, name)
    }

    fn launch(dir: &Path, name: &str) -> Result<PrivatePipeWire, Skip> {
        let Some(program) = which("pipewire") else {
            return Err(crate::skip("pipewire not installed"));
        };
        assert!(
            dir.join(name).as_os_str().len() < 100,
            "the PipeWire socket path {} does not fit sockaddr_un",
            dir.join(name).display()
        );
        std::fs::write(config_path(dir, name), CONFIG.replace("{name}", name))
            .expect("cannot write the PipeWire configuration");
        let daemon = spawn(&program, dir, name);
        let mut pipewire = PrivatePipeWire {
            daemon,
            dir: dir.to_owned(),
            name: name.to_owned(),
            _temp: None,
        };
        pipewire.wait_listening();
        Ok(pipewire)
    }

    /// Kills the daemon, as a crash would, and starts it again on the same socket.
    pub fn restart(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
        // The new one finds the old socket unlocked and replaces it.
        let program = which("pipewire").expect("pipewire went away");
        self.daemon = spawn(&program, &self.dir, &self.name);
        self.wait_listening();
    }

    /// Stops the daemon for good, as when PipeWire is not running at all.
    pub fn stop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
    }

    /// Waits until the daemon listens. A killed daemon leaves its socket file behind, so only a
    /// connection tells.
    fn wait_listening(&mut self) {
        let deadline = Instant::now() + PATIENCE;
        while std::os::unix::net::UnixStream::connect(self.socket()).is_err() {
            if let Some(status) = self.daemon.try_wait().unwrap() {
                panic!("the private pipewire exited with {status}");
            }
            assert!(Instant::now() < deadline, "the private pipewire does not listen");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// The daemon's socket; its path is a `remote.name` that reaches it.
    pub fn socket(&self) -> PathBuf {
        self.dir.join(&self.name)
    }

    /// The directory the socket is in.
    pub fn runtime_dir(&self) -> &Path {
        &self.dir
    }

    /// The daemon's process id.
    pub fn pid(&self) -> u32 {
        self.daemon.id()
    }

    /// The variables that make a process a client of this daemon, the way libpipewire reads the
    /// environment.
    pub fn env(&self) -> Vec<(String, String)> {
        vec![
            ("PIPEWIRE_RUNTIME_DIR".to_owned(), self.dir.display().to_string()),
            ("PIPEWIRE_REMOTE".to_owned(), self.name.clone()),
        ]
    }

    /// Makes `command` a client of this daemon.
    pub fn apply(&self, command: &mut Command) {
        command.envs(self.env());
    }
}

impl Drop for PrivatePipeWire {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
        let _ = std::fs::remove_file(config_path(&self.dir, &self.name));
    }
}

fn config_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}-skarn-test.conf"))
}

/// Starts `pipewire` with the configuration in `dir`, its socket there too, and nothing of the
/// user's environment: no configuration drop-ins, no bus, no runtime directory but `dir`.
fn spawn(program: &Path, dir: &Path, name: &str) -> Child {
    let mut command = Command::new(program);
    command
        .arg("-c")
        .arg(config_path(dir, name))
        .env_clear()
        .env("PIPEWIRE_RUNTIME_DIR", dir)
        .env("XDG_RUNTIME_DIR", dir)
        .env("XDG_CONFIG_HOME", dir.join("pipewire-config"))
        .env("HOME", dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    die_with_parent(&mut command);
    command.spawn().expect("cannot start pipewire")
}

/// What the stream's thread reports.
enum Report {
    Node(u32),
    Linked(usize),
    Failed(String),
}

enum Order {
    Quit,
}

/// A client playing silence into a sink of a [`PrivatePipeWire`]. Stops when dropped.
pub struct TestStream {
    reports: mpsc::Receiver<Report>,
    orders: pw::channel::Sender<Order>,
    thread: Option<JoinHandle<()>>,
    node: Option<u32>,
    linked: usize,
}

impl TestStream {
    /// Plays silence as `app_name` with `application.process.id = pid`, targeting the sink named
    /// `sink` (`node.name`) and linked to it.
    pub fn play(pw: &PrivatePipeWire, app_name: &str, pid: u32, sink: &str) -> TestStream {
        let socket = pw.socket().display().to_string();
        let (reports_tx, reports) = mpsc::channel();
        let (orders, orders_rx) = pw::channel::channel();
        let app_name = app_name.to_owned();
        let sink = sink.to_owned();
        let thread = std::thread::Builder::new()
            .name("pw-test-stream".into())
            .spawn(move || {
                if let Err(err) = play(&socket, &app_name, pid, &sink, reports_tx.clone(), orders_rx) {
                    let _ = reports_tx.send(Report::Failed(err.to_string()));
                }
            })
            .expect("cannot start the test stream");
        TestStream {
            reports,
            orders,
            thread: Some(thread),
            node: None,
            linked: 0,
        }
    }

    fn next(&mut self, deadline: Instant) -> bool {
        match self
            .reports
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            Ok(Report::Node(node)) => self.node = Some(node),
            Ok(Report::Linked(count)) => self.linked = count,
            Ok(Report::Failed(err)) => panic!("the test stream failed: {err}"),
            Err(_) => return false,
        }
        true
    }

    /// The stream's node id, once PipeWire gave it one.
    pub fn node_id(&mut self) -> u32 {
        let deadline = Instant::now() + PATIENCE;
        while self.node.is_none() {
            assert!(self.next(deadline), "the test stream got no node");
        }
        self.node.unwrap()
    }

    /// Waits until each of its ports is linked to the sink, and returns how many links it made.
    pub fn wait_linked(&mut self) -> usize {
        let deadline = Instant::now() + PATIENCE;
        while self.linked == 0 {
            assert!(self.next(deadline), "the test stream was not linked to its sink");
        }
        self.linked
    }
}

impl Drop for TestStream {
    fn drop(&mut self) {
        let _ = self.orders.send(Order::Quit);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// A port as the registry announced it.
#[derive(Clone)]
struct Port {
    id: u32,
    node: u32,
    output: bool,
    channel: Option<String>,
}

/// Links the stream's output ports to the sink's input ports, channel to channel, once both
/// exist, as a session manager would. The link factory wants the ports, which the registry names.
struct Linker {
    core: pw::core::CoreRc,
    sink_name: String,
    sink: Option<u32>,
    own: Option<u32>,
    ports: Vec<Port>,
    links: Vec<pw::link::Link>,
    reports: mpsc::Sender<Report>,
}

impl Linker {
    fn try_link(&mut self) {
        let (Some(own), Some(sink)) = (self.own, self.sink) else {
            return;
        };
        let outputs: Vec<Port> = self
            .ports
            .iter()
            .filter(|port| port.node == own && port.output)
            .cloned()
            .collect();
        let inputs: Vec<Port> = self
            .ports
            .iter()
            .filter(|port| port.node == sink && !port.output)
            .cloned()
            .collect();
        // Every channel's port on both sides, announced one by one.
        if outputs.len() < CHANNELS || inputs.len() < CHANNELS || !self.links.is_empty() {
            return;
        }
        for (index, output) in outputs.iter().enumerate() {
            let input = inputs
                .iter()
                .find(|input| input.channel.is_some() && input.channel == output.channel)
                .or_else(|| inputs.get(index))
                .or_else(|| inputs.first());
            let Some(input) = input else {
                continue;
            };
            let link = self.core.create_object::<pw::link::Link>(
                "link-factory",
                &properties! {
                    "link.output.node" => own.to_string(),
                    "link.output.port" => output.id.to_string(),
                    "link.input.node" => sink.to_string(),
                    "link.input.port" => input.id.to_string(),
                    "object.linger" => "false",
                },
            );
            match link {
                Ok(link) => self.links.push(link),
                Err(err) => {
                    let _ = self.reports.send(Report::Failed(format!("link: {err}")));
                    return;
                }
            }
        }
        let _ = self.reports.send(Report::Linked(self.links.len()));
    }
}

/// The stream's thread: plays silence until told to quit.
fn play(
    socket: &str,
    app_name: &str,
    pid: u32,
    sink: &str,
    reports: mpsc::Sender<Report>,
    orders: pw::channel::Receiver<Order>,
) -> Result<(), pw::Error> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    // The client carries the application's name and pid too: a mixer resolves a stream's
    // application through its client (00 A29), and the node's own properties are the fallback.
    let core = context.connect_rc(Some(properties! {
        *pw::keys::REMOTE_NAME => socket,
        *pw::keys::APP_NAME => app_name,
        *pw::keys::APP_PROCESS_ID => pid.to_string(),
    }))?;
    let stream = StreamRc::new(
        core.clone(),
        "skarn-test-stream",
        properties! {
            *pw::keys::MEDIA_TYPE => "Audio",
            *pw::keys::MEDIA_CATEGORY => "Playback",
            *pw::keys::MEDIA_ROLE => "Music",
            *pw::keys::APP_NAME => app_name,
            *pw::keys::APP_PROCESS_ID => pid.to_string(),
            "target.object" => sink,
            *pw::keys::NODE_NAME => format!("skarn-test-stream-{app_name}"),
            *pw::keys::AUDIO_CHANNELS => CHANNELS.to_string(),
            "adapter.auto-port-config" => "{ mode = dsp monitor = false position = preserve }",
        },
    )?;
    let linker = Rc::new(RefCell::new(Linker {
        core: core.clone(),
        sink_name: sink.to_owned(),
        sink: None,
        own: None,
        ports: Vec::new(),
        links: Vec::new(),
        reports: reports.clone(),
    }));
    let registry = core.get_registry_rc()?;
    let _registry_listener = registry
        .add_listener_local()
        .global({
            let linker = linker.clone();
            move |global| {
                let Some(props) = global.props else {
                    return;
                };
                let mut linker = linker.borrow_mut();
                match global.type_ {
                    pw::types::ObjectType::Node if props.get("node.name") == Some(linker.sink_name.as_str()) => {
                        linker.sink = Some(global.id);
                    }
                    pw::types::ObjectType::Port => {
                        let Some(node) = props.get("node.id").and_then(|node| node.parse().ok()) else {
                            return;
                        };
                        linker.ports.push(Port {
                            id: global.id,
                            node,
                            output: props.get("port.direction") == Some("out"),
                            channel: props.get("audio.channel").map(str::to_owned),
                        });
                    }
                    _ => return,
                }
                linker.try_link();
            }
        })
        .register();
    let _listener = stream
        .add_local_listener_with_user_data(linker.clone())
        .state_changed(|stream, linker, _old, new| {
            if matches!(new, StreamState::Paused | StreamState::Streaming) {
                let mut linker = linker.borrow_mut();
                if linker.own.is_none() {
                    let node = stream.node_id();
                    linker.own = Some(node);
                    let _ = linker.reports.send(Report::Node(node));
                    linker.try_link();
                }
            }
        })
        .process(|stream, _| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let datas = buffer.datas_mut();
            let Some(data) = datas.first_mut() else {
                return;
            };
            let stride = CHANNELS * size_of::<f32>();
            let size = data.data().map_or(0, |bytes| {
                bytes.fill(0);
                bytes.len() / stride * stride
            });
            let chunk = data.chunk_mut();
            *chunk.offset_mut() = 0;
            *chunk.stride_mut() = stride as i32;
            *chunk.size_mut() = size as u32;
        })
        .register()?;
    let mut info = spa::param::audio::AudioInfoRaw::new();
    info.set_format(spa::param::audio::AudioFormat::F32LE);
    info.set_rate(48_000);
    info.set_channels(CHANNELS as u32);
    let mut position = [0; spa::param::audio::MAX_CHANNELS];
    position[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
    position[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
    info.set_position(position);
    let format: Vec<u8> = spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(spa::pod::Object {
            type_: spa::sys::SPA_TYPE_OBJECT_Format,
            id: spa::sys::SPA_PARAM_EnumFormat,
            properties: info.into(),
        }),
    )
    .expect("an audio format pod")
    .0
    .into_inner();
    let mut params = [Pod::from_bytes(&format).expect("an audio format pod")];
    stream.connect(
        spa::utils::Direction::Output,
        None,
        StreamFlags::MAP_BUFFERS | StreamFlags::RT_PROCESS,
        &mut params,
    )?;
    let quit = mainloop.clone();
    let _orders = orders.attach(mainloop.loop_(), move |order| match order {
        Order::Quit => quit.quit(),
    });
    mainloop.run();
    let _ = stream.disconnect();
    Ok(())
}
