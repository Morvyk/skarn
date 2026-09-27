//! The session's IPC client (contract A25): `skarn-ipc`'s [`Client`] for requests, and a second
//! connection subscribed to the event stream, recorded by a background thread so a test can wait
//! for an event that came before it started waiting.
//!
//! Until the event stream exists (IPC.5), `subscribe` answers `unsupported`: the recorder is then
//! not started, [`Ipc::has_events`] is false and a scenario that needs events skips with
//! [`Ipc::require_events`]. Queries work either way; the waits on windows and layers poll them.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};
use skarn_ipc::model::{Layer, Output, Window};
use skarn_ipc::request::{LayersParams, OutputsParams, WindowsParams};
use skarn_ipc::{Client, ClientError, ErrorCode, Method};

use crate::{PATIENCE, Skip};

/// The events the recorder saw, in order, and whether the stream ended.
#[derive(Default)]
struct Log {
    events: Vec<Value>,
    ended: bool,
}

/// The IPC of one session.
pub struct Ipc {
    path: PathBuf,
    client: Mutex<Client>,
    log: Option<Arc<(Mutex<Log>, Condvar)>>,
}

impl Ipc {
    /// Connects to the socket at `path` and subscribes a second connection to every default
    /// topic with the snapshot.
    pub fn connect(path: &Path) -> Result<Ipc, ClientError> {
        let client = Client::connect_with(path, "skarn-e2e", Some(PATIENCE))?;
        let recorder = Client::connect_with(path, "skarn-e2e-events", Some(PATIENCE))?;
        let log = match recorder.subscribe(None, true) {
            Ok(mut stream) => {
                let log = Arc::new((Mutex::new(Log::default()), Condvar::new()));
                let shared = log.clone();
                std::thread::Builder::new()
                    .name("skarn-e2e-events".into())
                    .spawn(move || {
                        let (lock, changed) = &*shared;
                        while let Some(Ok(event)) = stream.next_value() {
                            lock.lock().unwrap().events.push(event);
                            changed.notify_all();
                        }
                        lock.lock().unwrap().ended = true;
                        changed.notify_all();
                    })
                    .expect("cannot start the event recorder");
                Some(log)
            }
            Err(err) if err.code() == Some(ErrorCode::Unsupported) => None,
            Err(err) => return Err(err),
        };
        Ok(Ipc {
            path: path.to_owned(),
            client: Mutex::new(client),
            log,
        })
    }

    /// The socket's path (what `SKARN_SOCKET` holds for the session's clients).
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// A typed call.
    pub fn call<M: Method>(&self, params: &M) -> Result<M::Reply, ClientError> {
        self.client.lock().unwrap_or_else(|p| p.into_inner()).call(params)
    }

    /// A request by method name with JSON params (`Value::Null`: none); the `ok` object as sent.
    pub fn request(&self, method: &str, params: Value) -> Result<Value, ClientError> {
        let mut object = Map::new();
        object.insert("method".into(), method.into());
        if !params.is_null() {
            object.insert("params".into(), params);
        }
        self.client
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .request_raw(object)
    }

    /// Runs an action given in its bind syntax (`json!("close-window")`,
    /// `json!({"focus-workspace": 2})`).
    pub fn action(&self, action: Value) -> Result<Value, ClientError> {
        self.request("action", action)
    }

    /// Every window.
    pub fn windows(&self) -> Vec<Window> {
        self.call(&WindowsParams {}).expect("the windows query failed").windows
    }

    /// Every output.
    pub fn outputs(&self) -> Vec<Output> {
        self.call(&OutputsParams {}).expect("the outputs query failed").outputs
    }

    /// Every layer surface.
    pub fn layers(&self) -> Vec<Layer> {
        self.call(&LayersParams::default())
            .expect("the layers query failed")
            .layers
    }

    /// Waits until a window matches, polling the `windows` query.
    pub fn wait_window(&self, pred: impl Fn(&Window) -> bool, timeout: Duration) -> Window {
        crate::wait_until("a matching window", timeout, || {
            self.windows().into_iter().find(|w| pred(w))
        })
    }

    /// Waits until no window matches.
    pub fn wait_no_window(&self, pred: impl Fn(&Window) -> bool, timeout: Duration) {
        crate::wait_until("the window to go", timeout, || {
            (!self.windows().iter().any(&pred)).then_some(())
        })
    }

    /// Waits until a layer surface matches, polling the `layers` query.
    pub fn wait_for_layer(&self, pred: impl Fn(&Layer) -> bool, timeout: Duration) -> Layer {
        crate::wait_until("a matching layer surface", timeout, || {
            self.layers().into_iter().find(|l| pred(l))
        })
    }

    /// Whether the event stream is recorded (Skarn has it).
    pub fn has_events(&self) -> bool {
        self.log.is_some()
    }

    /// Skips a scenario that needs the event stream when Skarn does not have it yet.
    pub fn require_events(&self) -> Result<(), Skip> {
        if self.has_events() {
            Ok(())
        } else {
            Err(crate::tools::skip("ipc: this Skarn has no event stream"))
        }
    }

    /// The events so far.
    pub fn events(&self) -> Vec<Value> {
        let (lock, _) = &**self.log.as_ref().expect("no event stream (see Ipc::require_events)");
        lock.lock().unwrap().events.clone()
    }

    /// How many events were recorded so far, to wait for one that comes after this point.
    pub fn mark(&self) -> usize {
        self.log
            .as_ref()
            .map(|log| log.0.lock().unwrap().events.len())
            .unwrap_or(0)
    }

    /// Waits for an event matching `pred` among all recorded (the ones that came before the
    /// call included).
    pub fn wait_for(&self, pred: impl Fn(&Value) -> bool, timeout: Duration) -> Value {
        self.wait_for_after(0, pred, timeout)
    }

    /// Waits for an event matching `pred` recorded after [`Ipc::mark`] gave `mark`.
    pub fn wait_for_after(&self, mark: usize, pred: impl Fn(&Value) -> bool, timeout: Duration) -> Value {
        let (lock, changed) = &**self.log.as_ref().expect("no event stream (see Ipc::require_events)");
        let deadline = Instant::now() + timeout;
        let mut log = lock.lock().unwrap();
        let mut seen = mark;
        loop {
            if let Some(event) = log.events[seen.min(log.events.len())..].iter().find(|e| pred(e)) {
                return event.clone();
            }
            seen = log.events.len();
            if log.ended {
                panic!("the event stream ended before a matching event came");
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                panic!(
                    "no matching event within {timeout:?}; the last ones: {}",
                    tail(&log.events)
                );
            }
            log = changed.wait_timeout(log, left).unwrap().0;
        }
    }

    /// Waits for an event named `name` (`"window-opened"`) after `mark`.
    pub fn wait_event(&self, mark: usize, name: &str) -> Value {
        self.wait_for_after(mark, |e| e.get("event") == Some(&json!(name)), PATIENCE)
    }
}

/// The last few events, for a failure message.
fn tail(events: &[Value]) -> String {
    let start = events.len().saturating_sub(5);
    events[start..]
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n  ")
}
