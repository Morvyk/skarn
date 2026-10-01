//! Private, unprivileged helper. It accepts only tokens from its own discovery and
//! fixed brightness operations; it never accepts paths or shell commands over IPC.
#[path = "../process.rs"]
mod process;
mod service;
use skarn_settings::hardware_protocol::Request;
use std::{
    io::{BufRead, Write},
    path::PathBuf,
    time::Duration,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut sysfs = PathBuf::from("/sys");
    let mut ddc = PathBuf::from("ddcutil");
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--sysfs-root") => sysfs = args.next().ok_or("--sysfs-root needs a path")?.into(),
            Some("--ddcutil") => ddc = args.next().ok_or("--ddcutil needs a path")?.into(),
            Some("--help") => {
                println!("skarn-settings-hardware [--sysfs-root PATH] [--ddcutil PATH]\nPrivate JSON-lines brightness helper; existing device permissions apply.");
                return Ok(());
            }
            _ => return Err("Unknown hardware helper argument".into()),
        }
    }
    let mut service = service::Service::new(sysfs, ddc, Duration::from_secs(8));
    // EOF cancels a running DDC process too. The GUI keeps stdin open for this helper's life.
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut input = std::io::stdin().lock();
        loop {
            let mut line = Vec::new();
            match std::io::Read::take(&mut input, 4097).read_until(b'\n', &mut line) {
                Ok(0) | Err(_) => break,
                Ok(n) if n > 4096 => break,
                Ok(_) => {
                    if sender
                        .send(serde_json::from_slice::<Request>(&line).map_err(|e| e.to_string()))
                        .is_err()
                    {
                        return;
                    }
                }
            }
        }
        process::CANCELLED.store(true, std::sync::atomic::Ordering::Release);
    });
    let mut output = std::io::stdout().lock();
    for request in receiver {
        let reply = request.and_then(|request| service.handle(request));
        if process::CANCELLED.load(std::sync::atomic::Ordering::Acquire) {
            break;
        }
        serde_json::to_writer(&mut output, &reply)?;
        writeln!(output)?;
        output.flush()?;
    }
    Ok(())
}
