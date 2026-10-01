//! The actual helper receives only private sysfs/DDC fixtures. Owner EOF cancels commands,
//! including subprocess descendants, rather than waiting for their normal eight-second limit.
#![cfg(feature = "hardware")]
use std::{
    io::Write,
    os::unix::fs::PermissionsExt,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

#[test]
fn closing_the_owner_cancels_the_real_helper_and_its_ddc_process_group() {
    let dir = tempfile::tempdir().unwrap();
    let sysfs = dir.path().join("sys");
    std::fs::create_dir_all(&sysfs).unwrap();
    let ddc = dir.path().join("ddc");
    let pidfile = dir.path().join("ddc.pid");
    // The path is passed as an argument to Python, never interpolated into a shell.
    std::fs::write(&ddc, "#!/usr/bin/env python3\nimport os,time\nopen(os.environ['FIXTURE_PID'], 'w').write(str(os.getpid()))\ntime.sleep(30)\n").unwrap();
    std::fs::set_permissions(&ddc, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_skarn-settings-hardware"))
        .args([
            "--sysfs-root",
            sysfs.to_str().unwrap(),
            "--ddcutil",
            ddc.to_str().unwrap(),
        ])
        .env("FIXTURE_PID", &pidfile)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    struct Cleanup(std::process::Child, std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            if let Ok(pid) = std::fs::read_to_string(&self.1) {
                if let Some(pid) = pid
                    .parse::<i32>()
                    .ok()
                    .and_then(rustix::process::Pid::from_raw)
                {
                    let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
                }
            }
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut input = child.stdin.take().unwrap();
    let mut guard = Cleanup(child, pidfile.clone());
    writeln!(input, "{{\"method\":\"discover\"}}").unwrap();
    let deadline = Instant::now() + Duration::from_secs(4);
    while !pidfile.exists() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(input);
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if let Some(status) = guard.0.try_wait().unwrap() {
            assert!(status.success());
            break;
        }
        assert!(Instant::now() < deadline, "helper failed to cancel on EOF");
        std::thread::sleep(Duration::from_millis(10));
    }
    let pid = std::fs::read_to_string(pidfile).unwrap();
    assert!(
        !std::path::Path::new(&format!("/proc/{pid}")).exists(),
        "DDC child is reaped"
    );
}
