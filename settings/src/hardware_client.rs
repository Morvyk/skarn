//! Hardware I/O is an explicitly requested private helper, never compositor or UI-thread work.
//! Slider changes are debounced and coalesced by device, including while a DDC command is busy.
use crate::app::Message;
use iced::futures::{channel::mpsc, SinkExt, StreamExt};
use skarn_settings::hardware_protocol::{Reply, Request};
use std::{
    collections::BTreeMap,
    io::{Read, Write},
    os::{fd::OwnedFd, unix::process::CommandExt},
    path::PathBuf,
    process::{Command, Stdio},
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

#[derive(Default)]
struct Queue {
    discover: bool,
    values: BTreeMap<String, f64>,
    changed: Option<Instant>,
    stop: bool,
}
#[derive(Clone)]
pub struct Control {
    queue: Arc<(Mutex<Queue>, Condvar)>,
    cancel: Arc<OwnedFd>,
}
impl std::fmt::Debug for Control {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HardwareControl")
    }
}
impl Control {
    pub fn refresh(&self) {
        let mut q = self.queue.0.lock().unwrap();
        q.discover = true;
        q.values.clear();
        self.queue.1.notify_one();
    }
    pub fn set(&self, token: String, value: f64) {
        let mut q = self.queue.0.lock().unwrap();
        q.values.insert(token, value);
        q.changed = Some(Instant::now());
        self.queue.1.notify_one();
    }
    fn stop(&self) {
        self.queue.0.lock().unwrap().stop = true;
        self.queue.1.notify_one();
        let _ = rustix::io::write(&*self.cancel, &1u64.to_ne_bytes());
    }
}
struct Worker {
    control: Control,
    thread: Option<std::thread::JoinHandle<()>>,
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.control.stop();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn program() -> PathBuf {
    if let Some(path) = std::env::var_os("SKARN_SETTINGS_HARDWARE") {
        return path.into();
    }
    if let Some(dir) = option_env!("SKARN_LIBEXECDIR") {
        return PathBuf::from(dir).join("skarn-settings-hardware");
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for path in [
                dir.join("skarn-settings-hardware"),
                dir.join("../lib/skarn/skarn-settings-hardware"),
                dir.join("../libexec/skarn/skarn-settings-hardware"),
            ] {
                if path.is_file() {
                    return path;
                }
            }
        }
    }
    "skarn-settings-hardware".into()
}

fn run(control: &Control, sender: &mpsc::UnboundedSender<Message>) -> Result<(), String> {
    run_command(control, sender, Command::new(program()))
}

fn run_command(
    control: &Control,
    sender: &mpsc::UnboundedSender<Message>,
    mut command: Command,
) -> Result<(), String> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|e| format!("Hardware helper unavailable: {e}"))?;
    let mut input = child.stdin.take().ok_or("missing helper input")?;
    let mut output = child.stdout.take().ok_or("missing helper output")?;
    let result = (|| {
        rustix::fs::fcntl_setfl(&output, rustix::fs::OFlags::NONBLOCK)
            .map_err(|e| e.to_string())?;
        loop {
            let request = {
                let mut q = control.queue.0.lock().unwrap();
                loop {
                    if q.stop {
                        return Ok(());
                    }
                    if q.discover {
                        q.discover = false;
                        break Request::Discover;
                    }
                    if !q.values.is_empty() {
                        let age = q.changed.map(|t| t.elapsed()).unwrap_or_default();
                        if age < Duration::from_millis(150) {
                            q = control
                                .queue
                                .1
                                .wait_timeout(q, Duration::from_millis(150) - age)
                                .unwrap()
                                .0;
                            continue;
                        }
                        let (token, percent) = q.values.pop_first().unwrap();
                        break Request::Set { token, percent };
                    }
                    q = control.queue.1.wait(q).unwrap();
                }
            };
            let discover = matches!(request, Request::Discover);
            let sent = match &request {
                Request::Set { token, percent } => Some((token.clone(), *percent)),
                _ => None,
            };
            serde_json::to_writer(&mut input, &request).map_err(|e| e.to_string())?;
            input.write_all(b"\n").map_err(|e| e.to_string())?;
            input.flush().map_err(|e| e.to_string())?;
            let mut line = Vec::new();
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                use rustix::event::{PollFd, PollFlags};
                let time = rustix::event::Timespec::try_from(
                    deadline.saturating_duration_since(Instant::now()),
                )
                .map_err(|e| e.to_string())?;
                let mut fds = [
                    PollFd::new(&output, PollFlags::IN),
                    PollFd::new(&*control.cancel, PollFlags::IN),
                ];
                match rustix::event::poll(&mut fds, Some(&time)) {
                    Err(rustix::io::Errno::INTR) => continue,
                    Err(e) => return Err(e.to_string()),
                    Ok(0) => return Err("Hardware helper timed out".into()),
                    Ok(_) => {}
                }
                if !fds[1].revents().is_empty() {
                    return Ok(());
                }
                let mut bytes = [0; 8192];
                match output.read(&mut bytes) {
                    Ok(0) => return Err("Hardware helper closed".into()),
                    Ok(n) => line.extend_from_slice(&bytes[..n]),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
                    Err(e) => return Err(e.to_string()),
                }
                if line.len() > 256 * 1024 {
                    return Err("Hardware reply exceeded its limit".into());
                }
                if line.ends_with(b"\n") {
                    break;
                }
            }
            let reply = serde_json::from_slice::<Result<Reply, String>>(&line)
                .map_err(|e| e.to_string())?;
            if sender
                .unbounded_send(Message::HardwareReply {
                    discover,
                    sent,
                    result: reply,
                })
                .is_err()
            {
                return Ok(());
            }
        }
    })();
    // EOF asks the helper to cancel its active subprocess group and reap it before exiting.
    drop(input);
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if child.try_wait().ok().flatten().is_some() {
            return result;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    if let Some(pid) = rustix::process::Pid::from_raw(child.id() as i32) {
        let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
    }
    let _ = child.wait();
    result
}

pub fn events() -> impl iced::futures::Stream<Item = Message> {
    iced::stream::channel(4, move |mut output: mpsc::Sender<Message>| async move {
        let cancel = match rustix::event::eventfd(
            0,
            rustix::event::EventfdFlags::CLOEXEC | rustix::event::EventfdFlags::NONBLOCK,
        ) {
            Ok(fd) => Arc::new(fd),
            Err(e) => {
                let _ = output
                    .send(Message::HardwareReply {
                        discover: true,
                        sent: None,
                        result: Err(e.to_string()),
                    })
                    .await;
                return;
            }
        };
        let control = Control {
            queue: Arc::new((
                Mutex::new(Queue {
                    discover: true,
                    ..Default::default()
                }),
                Condvar::new(),
            )),
            cancel,
        };
        let worker = control.clone();
        let (sender, mut receiver) = mpsc::unbounded();
        let thread = std::thread::spawn(move || {
            if let Err(error) = run(&worker, &sender) {
                let _ = sender.unbounded_send(Message::HardwareReply {
                    discover: true,
                    sent: None,
                    result: Err(error),
                });
            }
        });
        let _worker = Worker {
            control: control.clone(),
            thread: Some(thread),
        };
        let _ = output.send(Message::HardwareReady(control)).await;
        while let Some(message) = receiver.next().await {
            if output.send(message).await.is_err() {
                break;
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn slider_bursts_are_coalesced_and_cancellation_reaps_the_fixture() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake-helper");
        let log = dir.path().join("commands");
        std::fs::write(&script, "#!/usr/bin/env python3\nimport sys,json\nfor line in sys.stdin:\n with open(sys.argv[1], 'a') as log: log.write(line)\n print(json.dumps({'Ok': {'devices': [], 'warning': None}}), flush=True)\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let control = Control {
            queue: Arc::new((Mutex::new(Queue::default()), Condvar::new())),
            cancel: Arc::new(
                rustix::event::eventfd(
                    0,
                    rustix::event::EventfdFlags::CLOEXEC | rustix::event::EventfdFlags::NONBLOCK,
                )
                .unwrap(),
            ),
        };
        for value in 0..40 {
            control.set("fixture-device".into(), f64::from(value));
        }
        let (sender, mut receiver) = mpsc::unbounded();
        let actor = control.clone();
        let mut command = Command::new(script);
        command.arg(&log);
        let worker = std::thread::spawn(move || run_command(&actor, &sender, command));
        let deadline = Instant::now() + Duration::from_secs(4);
        let reply = loop {
            if let Ok(reply) = receiver.try_recv() {
                break reply;
            }
            assert!(Instant::now() < deadline, "fixture did not reply");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(matches!(
            reply,
            Message::HardwareReply {
                sent: Some((_, 39.0)),
                result: Ok(_),
                ..
            }
        ));
        control.stop();
        worker.join().unwrap().unwrap();
        let lines = std::fs::read_to_string(log).unwrap();
        assert_eq!(lines.lines().count(), 1);
        assert!(lines.contains("39.0"));
    }
}
