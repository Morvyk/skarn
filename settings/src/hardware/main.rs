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
    let mut input = std::io::stdin().lock();
    let mut output = std::io::stdout().lock();
    loop {
        // Read at most a small request, without unbounded allocation on a bad peer.
        let mut line = Vec::new();
        let n = std::io::Read::take(&mut input, 4097).read_until(b'\n', &mut line)?;
        if n == 0 {
            break;
        }
        if n > 4096 {
            return Err("hardware request exceeds 4096 bytes".into());
        }
        let reply = serde_json::from_slice::<Request>(&line)
            .map_err(|e| e.to_string())
            .and_then(|request| service.handle(request));
        serde_json::to_writer(&mut output, &reply)?;
        writeln!(output)?;
        output.flush()?;
    }
    Ok(())
}
