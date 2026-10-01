//! Opt-in startup/idle benchmark using only the harness's private compositor and bus.
use skarn_e2e::*;
use std::time::{Duration, Instant};

fn process_ticks(pid: u32) -> u64 {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let fields: Vec<_> = stat
        .rsplit_once(')')
        .unwrap()
        .1
        .split_whitespace()
        .collect();
    fields[11].parse::<u64>().unwrap() + fields[12].parse::<u64>().unwrap()
}

scenario! {
    fn settings_startup_and_idle() -> Result<(), Skip> {
        gate()?;
        let Ok(runs) = std::env::var("SKARN_SETTINGS_BENCH_RUNS") else { return Ok(()); };
        let runs: usize = runs.parse().unwrap();
        assert!((1..=30).contains(&runs));
        let s = SessionBuilder::new().no_outputs().output("TEST", 3840, 2160, 60).scale("TEST", 1.5).start()?;
        let mut frames = vec![];
        let mut resident = vec![];
        let ticks_per_second: f64 = String::from_utf8(std::process::Command::new("getconf").arg("CLK_TCK").output().unwrap().stdout).unwrap().trim().parse().unwrap();
        let mut idle_cpu_percent = 0.;
        for run in 0..runs {
            let mut app = s.spawn_with(&["skarn-settings", "--config", s.config_path().to_str().unwrap(), "--socket", s.ipc().path().to_str().unwrap(), "--validator", s.skarn_path().to_str().unwrap()], &[("SKARN_SETTINGS_TRACE_STARTUP", "1")]);
            let elapsed = wait_until("settings first frame", Duration::from_secs(10), || {
                let log = app.log();
                let tail = log.split("startup: first frame at ").nth(1)?;
                tail.split_whitespace().next()?.parse::<f64>().ok()
            });
            s.wait_window(|w| w.app_id == "skarn-settings" && w.visible);
            s.park_pointer(); s.wait_idle();
            let status = std::fs::read_to_string(format!("/proc/{}/status", app.pid())).unwrap();
            let rss: u64 = status.lines().find(|l| l.starts_with("VmRSS:")).unwrap().split_whitespace().nth(1).unwrap().parse().unwrap();
            frames.push(elapsed); resident.push(rss);
            if run + 1 == runs {
                // No pointer or keyboard input during this interval. Reading /proc does not
                // wake the client, and its one-shot startup subscription has already ended.
                let before = process_ticks(app.pid());
                let start = Instant::now();
                std::thread::sleep(Duration::from_secs(2));
                idle_cpu_percent = (process_ticks(app.pid()) - before) as f64 / ticks_per_second / start.elapsed().as_secs_f64() * 100.;
            }
            app.terminate();
        }
        frames.sort_by(f64::total_cmp); resident.sort();
        let report = serde_json::json!({"runs":runs, "first_frame_ms":frames, "median_first_frame_ms":frames[runs/2], "median_rss_kib":resident[runs/2], "idle_cpu_percent":idle_cpu_percent, "output":"3840x2160@60 scale 1.5"});
        println!("SETTINGS_BENCH={report}");
        if let Ok(path) = std::env::var("SKARN_SETTINGS_BENCH_REPORT") { std::fs::write(path, format!("{report}\n")).unwrap(); }
        Ok(())
    }
}
