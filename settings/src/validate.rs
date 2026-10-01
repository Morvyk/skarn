//! Run the compositor's parser, preserving both diagnostics streams. The deadline
//! bounds a missing/broken validator; the child is killed and reaped on timeout.

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub fn run(executable: &Path, path: &Path) -> Result<String, String> {
    let mut child = Command::new(executable)
        .arg("--check-config")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("Cannot run {}: {err}", executable.display()))?;
    let read = |pipe: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            pipe.take(256 * 1024)
                .read_to_end(&mut bytes)
                .map(|_| String::from_utf8_lossy(&bytes).into_owned())
        })
    };
    let stdout = read(Box::new(child.stdout.take().expect("piped stdout")));
    let stderr = read(Box::new(child.stderr.take().expect("piped stderr")));
    let deadline = Instant::now() + Duration::from_secs(15);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            result => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(result
                    .err()
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| "Config validation timed out".into()));
            }
        }
    };
    let out = stdout
        .join()
        .map_err(|_| "validator stdout reader stopped")?
        .map_err(|e| e.to_string())?;
    let err = stderr
        .join()
        .map_err(|_| "validator stderr reader stopped")?
        .map_err(|e| e.to_string())?;
    let report = format!("{out}{err}");
    if status?.success() {
        Ok(report)
    } else {
        Err(if report.is_empty() {
            "Config validator failed without a diagnostic".into()
        } else {
            report
        })
    }
}
