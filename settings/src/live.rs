//! IPC queries run off the UI thread. A separate subscription sleeps on the socket and wakes
//! the UI only for actual events; dropping it shuts down the descriptor and joins its reader.
use crate::{app::Message, Options};
use iced::futures::{channel::mpsc, SinkExt, StreamExt};
use skarn_ipc::{
    model::{ConfigInfo, Cursor},
    request::*,
    Client, Topic,
};
use std::{
    os::{fd::AsFd, unix::net::UnixStream},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

#[derive(Clone, Debug)]
pub struct Connection {
    pub client: Arc<Mutex<Client>>,
    pub path: PathBuf,
    pub features: Vec<String>,
    pub alive: Arc<AtomicBool>,
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    pub config: ConfigInfo,
    pub outputs: OutputSettingsReply,
    pub pointer_output: Option<String>,
    pub binds: Vec<skarn_ipc::model::Bind>,
    /// The names of the devices that move the pointer, for `[input.devices]`.
    pub pointing_devices: Vec<String>,
}

impl Connection {
    pub fn call<M: skarn_ipc::Method>(&self, params: &M) -> Result<M::Reply, String> {
        if !self.alive.load(Ordering::Acquire) {
            return Err("Compositor connection closed".into());
        }
        self.client
            .lock()
            .map_err(|_| "IPC worker stopped")?
            .call(params)
            .map_err(|e| e.to_string())
    }

    pub fn snapshot(&self) -> Result<Snapshot, String> {
        let config = self.call(&ConfigParams {})?.config;
        let outputs = if self.features.iter().any(|f| f == "output-settings") {
            self.call(&OutputSettingsParams {})?
        } else {
            let outputs = self
                .call(&OutputsParams {})?
                .outputs
                .into_iter()
                .map(|output| OutputSettings {
                    name: output.name.clone(),
                    modes: output.modes.clone(),
                    hdr_capable: Some(output.hdr.capable),
                    vrr_capable: Some(output.vrr.supported),
                    current: Some(output),
                    ..Default::default()
                })
                .collect();
            OutputSettingsReply {
                outputs,
                ..Default::default()
            }
        };
        let cursor: Option<Cursor> = self.call(&CursorParams {}).ok().map(|r| r.cursor);
        Ok(Snapshot {
            config,
            outputs,
            pointer_output: cursor.and_then(|c| c.output),
            binds: self.call(&BindsParams::default())?.binds,
            pointing_devices: pointing_devices(
                self.call(&skarn_ipc::request::InputDevicesParams {})
                    .map(|reply| reply.devices)
                    .unwrap_or_default(),
            ),
        })
    }
}

/// The names `[input.devices]` can be keyed by: of what moves the pointer, each once, sorted.
pub fn pointing_devices(devices: Vec<skarn_ipc::model::InputDevice>) -> Vec<String> {
    let names: std::collections::BTreeSet<String> = devices
        .into_iter()
        .filter(|device| device.capabilities.iter().any(|c| c == "pointer"))
        .map(|device| device.name)
        .filter(|name| !name.is_empty())
        .collect();
    names.into_iter().collect()
}

pub fn connect(options: &Options) -> Result<(Connection, Snapshot), String> {
    if options.offline {
        return Err("Offline mode".into());
    }
    let path = match &options.socket {
        Some(path) => path.clone(),
        None => skarn_ipc::socket::discover(&|name: &str| std::env::var_os(name))
            .map_err(|e| e.to_string())?,
    };
    let client = Client::connect_with(&path, "skarn-settings", Some(Duration::from_secs(4)))
        .map_err(|e| e.to_string())?;
    let features = client.hello().version.features.clone();
    let connection = Connection {
        client: Arc::new(Mutex::new(client)),
        path,
        features,
        alive: Arc::new(AtomicBool::new(true)),
    };
    let snapshot = connection.snapshot()?;
    Ok((connection, snapshot))
}

/// Canonical paths are compared only for files that exist; a missing config still has a stable
/// absolute parent and filename. Editing another file never tests that file on the live session.
pub fn same_file(a: &Path, b: &Path) -> bool {
    fn normalized(path: &Path) -> Option<PathBuf> {
        path.canonicalize()
            .ok()
            .or_else(|| Some(path.parent()?.canonicalize().ok()?.join(path.file_name()?)))
    }
    normalized(a)
        .zip(normalized(b))
        .is_some_and(|(a, b)| a == b)
}

struct Reader {
    stream: UnixStream,
    thread: Option<std::thread::JoinHandle<()>>,
    alive: Arc<AtomicBool>,
}
impl Drop for Reader {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub fn events(connection: Connection) -> impl iced::futures::Stream<Item = Message> {
    iced::stream::channel(8, move |mut output: mpsc::Sender<Message>| async move {
        let result = (|| {
            let mut client = Client::connect_with(
                &connection.path,
                "skarn-settings-events",
                Some(Duration::from_secs(4)),
            )
            .map_err(|e| e.to_string())?;
            // Cursor is permission-gated separately; losing it must not hide monitor events.
            let mut topics = vec![Topic::Outputs, Topic::Config, Topic::Focus, Topic::Binds];
            if client
                .hello()
                .permissions
                .allowed
                .contains(&skarn_ipc::Class::Cursor)
            {
                topics.push(Topic::Cursor);
            }
            client
                .call(&SubscribeParams {
                    topics: Some(topics),
                    snapshot: true,
                })
                .map_err(|e| e.to_string())?;
            let stream = UnixStream::from(
                client
                    .as_fd()
                    .try_clone_to_owned()
                    .map_err(|e| e.to_string())?,
            );
            Ok::<_, String>((stream, client.events()))
        })();
        let (stream, mut events) = match result {
            Ok(pair) => pair,
            Err(error) => {
                let _ = output.send(Message::LiveLost(error)).await;
                return;
            }
        };
        #[derive(Default)]
        struct Pending {
            refresh: bool,
            pointer: Option<Option<String>>,
            error: Option<String>,
        }
        let pending = Arc::new(Mutex::new(Pending::default()));
        let state = pending.clone();
        let (mut sender, mut receiver) = mpsc::channel(1);
        let alive = connection.alive.clone();
        let connected = alive.clone();
        let thread = std::thread::spawn(move || {
            while let Some(event) = events.next_value() {
                let mut pending = state.lock().unwrap();
                match event {
                    Ok(value) => {
                        let name = value.get("event").and_then(|v| v.as_str()).unwrap_or("");
                        if name == "cursor-changed" {
                            if let Some(cursor) = value
                                .get("cursor")
                                .cloned()
                                .and_then(|v| serde_json::from_value::<Cursor>(v).ok())
                            {
                                pending.pointer = Some(cursor.output);
                            }
                        } else if matches!(
                            name,
                            "outputs-snapshot"
                                | "output-added"
                                | "output-changed"
                                | "output-removed"
                                | "output-settings-changed"
                                | "config-changed"
                                | "focus-changed"
                                | "binds-snapshot"
                                | "bind-added"
                                | "bind-removed"
                                | "events-lost"
                        ) {
                            pending.refresh = true;
                        }
                    }
                    Err(error) => {
                        pending.error = Some(error.to_string());
                    }
                }
                let failed = pending.error.is_some();
                if pending.refresh || pending.pointer.is_some() || failed {
                    let _ = sender.try_send(());
                }
                drop(pending);
                if failed {
                    connected.store(false, Ordering::Release);
                    return;
                }
            }
            connected.store(false, Ordering::Release);
            state.lock().unwrap().error = Some("Compositor disconnected".into());
            let _ = sender.try_send(());
        });
        let _reader = Reader {
            stream,
            thread: Some(thread),
            alive,
        };
        while receiver.next().await.is_some() {
            let pending = std::mem::take(&mut *pending.lock().unwrap());
            if let Some(error) = pending.error {
                let _ = output.send(Message::LiveLost(error)).await;
                return;
            }
            if let Some(pointer) = pending.pointer {
                if output.send(Message::PointerOutput(pointer)).await.is_err() {
                    return;
                }
            }
            if pending.refresh && output.send(Message::LiveRefresh).await.is_err() {
                return;
            }
        }
        let _ = output
            .send(Message::LiveLost("Compositor event stream ended".into()))
            .await;
    })
}

impl PartialEq for Connection {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.alive, &other.alive)
    }
}
impl Eq for Connection {}
impl std::hash::Hash for Connection {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::hash::Hash::hash(&Arc::as_ptr(&self.alive), state);
    }
}
