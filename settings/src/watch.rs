//! Config watches sleep in poll until inotify or cancellation wakes them. Watching
//! parent directories survives editors' atomic renames and creation of a missing path.

use crate::app::Message;
use iced::futures::{channel::mpsc, SinkExt, StreamExt};
use rustix::event::{eventfd, EventfdFlags, PollFd, PollFlags};
use rustix::fs::inotify::{self, CreateFlags, WatchFlags};
use skarn_settings::document::Snapshot;
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;

struct Worker {
    stop: Arc<OwnedFd>,
    thread: Option<std::thread::JoinHandle<()>>,
}
impl Drop for Worker {
    fn drop(&mut self) {
        let _ = rustix::io::write(&*self.stop, &1u64.to_ne_bytes());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn ancestor(path: &Path) -> PathBuf {
    let mut dir = path.parent().unwrap_or(Path::new(".")).to_path_buf();
    while !dir.is_dir() {
        if !dir.pop() {
            return PathBuf::from(".");
        }
    }
    dir
}

pub fn events(path: &Path) -> impl iced::futures::Stream<Item = Message> {
    let path = path.to_path_buf();
    iced::stream::channel(4, move |mut output: mpsc::Sender<Message>| async move {
        let (sender, mut receiver) = mpsc::unbounded();
        let stop = match eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK) {
            Ok(stop) => Arc::new(stop),
            Err(err) => {
                let _ = output.send(Message::External(Err(err.to_string()))).await;
                return;
            }
        };
        let wake = stop.clone();
        let thread = std::thread::spawn(move || {
            let result = (|| -> Result<(), String> {
                let flags = WatchFlags::CREATE
                    | WatchFlags::CLOSE_WRITE
                    | WatchFlags::MOVED_TO
                    | WatchFlags::MOVED_FROM
                    | WatchFlags::DELETE
                    | WatchFlags::ATTRIB
                    | WatchFlags::DELETE_SELF
                    | WatchFlags::MOVE_SELF;
                let mut previous = None;
                loop {
                    let fd = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)
                        .map_err(|e| e.to_string())?;
                    inotify::add_watch(&fd, ancestor(&path), flags).map_err(|e| e.to_string())?;
                    if let Ok(target) = std::fs::canonicalize(&path) {
                        if ancestor(&target) != ancestor(&path) {
                            inotify::add_watch(&fd, ancestor(&target), flags)
                                .map_err(|e| e.to_string())?;
                        }
                    }
                    let snapshot = Snapshot::read(&path).map_err(|e| e.to_string())?;
                    if previous.as_ref() != Some(&snapshot) {
                        previous = Some(snapshot.clone());
                        if sender.unbounded_send(Ok(snapshot)).is_err() {
                            return Ok(());
                        }
                    }
                    let mut fds = [
                        PollFd::new(&fd, PollFlags::IN),
                        PollFd::new(&*wake, PollFlags::IN),
                    ];
                    match rustix::event::poll(&mut fds, None) {
                        Err(rustix::io::Errno::INTR) => continue,
                        Err(error) => return Err(error.to_string()),
                        Ok(_) => {}
                    }
                    if !fds[1].revents().is_empty() {
                        return Ok(());
                    }
                    let mut buffer = [MaybeUninit::uninit(); 8192];
                    let mut reader = inotify::Reader::new(fd.as_fd(), &mut buffer);
                    while reader.next().is_ok() {}
                    // Rearm before rereading: a replaced directory or symlink changes
                    // which parents matter. The snapshot comparison drops self-writes.
                }
            })();
            if let Err(error) = result {
                let _ = sender.unbounded_send(Err(error));
            }
        });
        let _worker = Worker {
            stop,
            thread: Some(thread),
        };
        while let Some(event) = receiver.next().await {
            if output.send(Message::External(event)).await.is_err() {
                break;
            }
        }
    })
}
