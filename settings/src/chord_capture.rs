//! A dedicated IPC connection for a pending capture. Progress is coalesced, the terminal reply
//! is retained, and dropping the subscription shuts down the socket and joins its worker.
use crate::{app::Message, hotkey_view::Edit};
use iced::futures::{channel::mpsc, SinkExt, StreamExt};
use skarn_ipc::{
    request::{CaptureChordParams, CaptureChordReply},
    Client, Event,
};
use std::{
    os::{fd::AsFd, unix::net::UnixStream},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Request {
    pub path: PathBuf,
    pub id: u64,
}
#[derive(Default)]
struct Pending {
    progress: Option<String>,
    result: Option<Result<CaptureChordReply, String>>,
}
struct Guard {
    socket: Arc<Mutex<Option<UnixStream>>>,
    cancelled: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}
impl Drop for Guard {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        if let Some(socket) = self.socket.lock().unwrap().as_ref() {
            let _ = socket.shutdown(std::net::Shutdown::Both);
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
pub fn events(request: &Request) -> impl iced::futures::Stream<Item = Message> {
    let request = request.clone();
    iced::stream::channel(4, move |mut output: mpsc::Sender<Message>| async move {
        let pending = Arc::new(Mutex::new(Pending::default()));
        let socket = Arc::new(Mutex::new(None));
        let cancelled = Arc::new(AtomicBool::new(false));
        let (mut tx, mut rx) = mpsc::channel(1);
        let data = pending.clone();
        let fd = socket.clone();
        let stop = cancelled.clone();
        let thread = std::thread::spawn(move || {
            let result = (|| {
                // The short handshake also bounds cancellation before we own a descriptor.
                let mut client = Client::connect_with(
                    &request.path,
                    "skarn-settings-capture",
                    Some(Duration::from_millis(500)),
                )
                .map_err(|e| e.to_string())?;
                *fd.lock().unwrap() = Some(UnixStream::from(
                    client
                        .as_fd()
                        .try_clone_to_owned()
                        .map_err(|e| e.to_string())?,
                ));
                if stop.load(Ordering::Acquire) {
                    return Err("Capture cancelled".into());
                }
                client.set_timeout(Some(Duration::from_secs(12)));
                client
                    .call_with_events(&CaptureChordParams {}, |event| {
                        if let Event::ChordCaptureProgress { modifiers } = event {
                            data.lock().unwrap().progress = Some(modifiers);
                            let _ = tx.try_send(());
                        }
                    })
                    .map_err(|e| e.to_string())
            })();
            data.lock().unwrap().result = Some(result);
            let _ = tx.try_send(());
        });
        let _guard = Guard {
            socket,
            cancelled,
            thread: Some(thread),
        };
        while rx.next().await.is_some() {
            let (progress, result) = {
                let mut state = pending.lock().unwrap();
                (state.progress.take(), state.result.take())
            };
            if let Some(progress) = progress {
                let _ = output
                    .send(Message::Hotkey(Edit::Progress(request.id, progress)))
                    .await;
            }
            if let Some(result) = result {
                let _ = output
                    .send(Message::Hotkey(Edit::Captured(request.id, result)))
                    .await;
                break;
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;

    #[test]
    fn dropping_capture_after_progress_closes_and_joins_the_pending_request() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("capture.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let peer = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut reader = BufReader::new(socket.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let request: serde_json::Value = serde_json::from_str(&line).unwrap();
            writeln!(socket, "{}", serde_json::json!({"id": request["id"], "ok": skarn_ipc::request::HelloReply::default()})).unwrap();
            line.clear();
            reader.read_line(&mut line).unwrap();
            let request: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["method"], "capture-chord");
            writeln!(
                socket,
                "{}",
                serde_json::json!({"event": "chord-capture-progress", "modifiers": "Super+Shift"})
            )
            .unwrap();
            line.clear();
            assert_eq!(
                reader.read_line(&mut line).unwrap(),
                0,
                "cancel must release the compositor capture owner"
            );
        });
        let mut stream = Box::pin(events(&Request { path, id: 42 }));
        let message = iced::futures::executor::block_on(stream.next()).unwrap();
        assert!(
            matches!(message, Message::Hotkey(Edit::Progress(42, ref value)) if value == "Super+Shift")
        );
        let start = std::time::Instant::now();
        drop(stream);
        assert!(start.elapsed() < Duration::from_secs(1));
        peer.join().unwrap();
    }
}
