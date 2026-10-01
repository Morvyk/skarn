//! Bounded subprocess execution. Nonblocking pipes avoid a reader thread stuck on
//! an inherited pipe after a failed program; every child is reaped on every path.

use std::{
    io::Read,
    os::unix::process::CommandExt,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

/// The private hardware helper sets this when its owner closes stdin. Its active command
/// then follows the same kill/reap path as a timeout, including any descendants holding pipes.
pub static CANCELLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn output(command: &mut Command, timeout: Duration) -> Result<String, String> {
    if CANCELLED.load(std::sync::atomic::Ordering::Acquire) {
        return Err("Operation cancelled".into());
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let mut child = command.spawn().map_err(|e| e.to_string())?;
    let result = (|| {
        let mut stdout = child.stdout.take().ok_or("missing stdout")?;
        let mut stderr = child.stderr.take().ok_or("missing stderr")?;
        rustix::fs::fcntl_setfl(&stdout, rustix::fs::OFlags::NONBLOCK)
            .map_err(|e| e.to_string())?;
        rustix::fs::fcntl_setfl(&stderr, rustix::fs::OFlags::NONBLOCK)
            .map_err(|e| e.to_string())?;
        let deadline = Instant::now() + timeout;
        let mut out = Vec::new();
        let mut err = Vec::new();
        loop {
            if CANCELLED.load(std::sync::atomic::Ordering::Acquire) {
                return Err("Operation cancelled".into());
            }
            drain(&mut stdout, &mut out)?;
            drain(&mut stderr, &mut err)?;
            if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
                drain(&mut stdout, &mut out)?;
                drain(&mut stderr, &mut err)?;
                let report = String::from_utf8_lossy(&[out, err].concat()).into_owned();
                return if status.success() {
                    Ok(report)
                } else {
                    Err(format!("{status}: {report}"))
                };
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "command timed out after {} seconds",
                    timeout.as_secs_f32()
                ));
            }
            // Only while a requested subprocess is active; never an idle subscription.
            std::thread::sleep(Duration::from_millis(10));
        }
    })();
    // A command may leave descendants holding pipes even after its own exit.
    if let Some(pid) = rustix::process::Pid::from_raw(child.id() as i32) {
        let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
    }
    let _ = child.wait();
    result
}

fn drain(pipe: &mut impl Read, buffer: &mut Vec<u8>) -> Result<(), String> {
    let mut chunk = [0; 8192];
    loop {
        match pipe.read(&mut chunk) {
            Ok(0) => return Ok(()),
            Ok(n) => {
                if buffer.len() + n > 256 * 1024 {
                    return Err("command output exceeded 256 KiB".into());
                }
                buffer.extend_from_slice(&chunk[..n]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.to_string()),
        }
    }
}
