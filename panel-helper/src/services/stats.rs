//! System statistics (01 §6.3.6, §7.3.11): the control centre's CPU, RAM, GPU and VRAM dials.
//!
//! **Only while watched.** Nothing is read while Skarn's `Watch` lacks `STATS`: the service sleeps
//! on the watch channel, so an idle helper costs nothing (01 §10). When the watch starts, the first
//! sample goes out at once and then one every [`SAMPLE_INTERVAL`]; when it ends, a sample still
//! being read is dropped unsent, so no `Upsert` follows the end of the watch. Every watch starts
//! afresh: the CPU needs two readings, so its first `Upsert` has `cpu_percent: None` rather than an
//! average over the minutes the dials were closed.
//!
//! **Sources.** `/proc/stat` and `/proc/meminfo`, parsed by hand ([HS §9]), or the files of
//! `SKARN_PANEL_PROC`. The GPU per `[panel.system_monitor] gpu`: NVIDIA through NVML (opened with
//! `dlopen` once, on the first watch, and kept; a machine without the driver simply has no NVIDIA),
//! AMD through amdgpu's `gpu_busy_percent` and `mem_info_vram_*` files, anything else (Intel in S2)
//! `Unsupported`. `SKARN_PANEL_GPU_STATS` replaces all of that with a command run through `sh -c`
//! once a sample, printing `util,used_mib,total_mib` like the port's `QS_SKARN_GPU_STATS`.
//! Every read happens on the blocking pool: NVML calls can stall while the GPU wakes up.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use nvml_wrapper::Nvml;
use skarn_panel_proto::common::bounds;
use skarn_panel_proto::panel::{
    Domain, GpuSource, GpuStats, GpuVendor, Object, PanelHelperConfig, Service, ServiceState, Stats, WatchSet,
};
use tokio::io::AsyncReadExt;
use tokio::sync::watch;
use tokio::time::MissedTickBehavior;

use super::{ServiceCx, ServiceSpec};

/// How often the dials move while watched.
pub const SAMPLE_INTERVAL: Duration = Duration::from_secs(1);

/// How long `SKARN_PANEL_GPU_STATS`'s command may take before its sample goes without a GPU. Longer
/// than one interval would only delay the next sample; the interval waits for a late one.
pub const COMMAND_PATIENCE: Duration = Duration::from_secs(2);

/// The most of the command's output read: one line is expected.
const COMMAND_OUTPUT: u64 = 4096;

/// Where the DRM devices are listed.
const SYS_DRM: &str = "/sys/class/drm";

/// The service's registry entry.
pub fn spec() -> ServiceSpec {
    ServiceSpec::new(Service::Stats, Some(Domain::Stats), run)
}

/// NVML, opened at most once per service start: `None` once opening it failed (no driver, no
/// library), which is final until the helper restarts.
type NvmlCell = Arc<OnceLock<Option<Nvml>>>;

async fn run(cx: ServiceCx) {
    // CPU and RAM can always be read; a missing GPU is a state of the GPU dials, not the service.
    cx.status(ServiceState::Ready);
    // Kept across watches: NVML is opened once per start of the service (01 §7.3.11).
    let nvml = NvmlCell::default();
    let sys_drm = PathBuf::from(SYS_DRM);
    let mut watch = cx.watch.clone();
    let mut config = cx.config.clone();
    loop {
        if watch.wait_for(|set| set.contains(WatchSet::STATS)).await.is_err() {
            return;
        }
        let readers = Readers::new(&cx, &config.borrow_and_update(), nvml.clone(), sys_drm.clone());
        if !watching(&cx, readers, &mut watch, &mut config).await {
            return;
        }
    }
}

/// Samples until the watch ends (`true`) or the helper does (`false`).
async fn watching(
    cx: &ServiceCx,
    readers: Readers,
    watch: &mut watch::Receiver<WatchSet>,
    config: &mut watch::Receiver<Arc<PanelHelperConfig>>,
) -> bool {
    tracing::debug!("the statistics are watched");
    let watched = |watch: &watch::Receiver<WatchSet>| watch.borrow().contains(WatchSet::STATS);
    let mut readers = Some(readers);
    let mut tick = tokio::time::interval(SAMPLE_INTERVAL);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            biased;
            changed = watch.changed() => {
                if changed.is_err() {
                    return false;
                }
                if !watched(watch) {
                    tracing::debug!("the statistics are no longer watched");
                    return true;
                }
                continue;
            }
            changed = config.changed() => {
                if changed.is_err() {
                    return false;
                }
                let gpu = config.borrow_and_update().gpu;
                if let Some(readers) = readers.as_mut() {
                    readers.set_source(gpu);
                }
                continue;
            }
            _ = tick.tick() => {}
        }
        // A sample dropped with its watch takes its readers along; the next watch makes new ones.
        let Some(taken) = readers.take() else {
            return true;
        };
        let sampled = tokio::select! {
            biased;
            changed = watch.wait_for(|set| !set.contains(WatchSet::STATS)) => {
                return changed.is_ok();
            }
            sampled = taken.sample() => sampled,
        };
        let (back, stats) = sampled;
        readers = Some(back);
        if !watched(watch) {
            return true;
        }
        cx.publish.upsert(Object::Stats(stats));
    }
}

// ---------------------------------------------------------------------------------------------
// Sampling
// ---------------------------------------------------------------------------------------------

/// What one watch reads with: the files, the GPU found for it, and the last CPU reading.
struct Readers {
    /// `/proc`, or `SKARN_PANEL_PROC`.
    proc_dir: PathBuf,
    sys_drm: PathBuf,
    source: GpuSource,
    /// `SKARN_PANEL_GPU_STATS`.
    command: Option<String>,
    nvml: NvmlCell,
    /// The GPU found; `None` until the first sample looks (again, after `source` changed).
    gpu: Option<Gpu>,
    /// The GPU's last good reading, repeated while a read fails for a moment.
    last_gpu: Option<GpuStats>,
    cpu: Option<CpuTimes>,
}

impl Readers {
    fn new(cx: &ServiceCx, config: &PanelHelperConfig, nvml: NvmlCell, sys_drm: PathBuf) -> Readers {
        Readers {
            proc_dir: cx.seams.proc_dir.clone().unwrap_or_else(|| PathBuf::from("/proc")),
            sys_drm,
            source: config.gpu,
            command: cx.seams.gpu_stats.clone(),
            nvml,
            gpu: None,
            last_gpu: None,
            cpu: None,
        }
    }

    fn set_source(&mut self, source: GpuSource) {
        if source != self.source {
            self.source = source;
            self.gpu = None;
            self.last_gpu = None;
        }
    }

    /// One sample, read on the blocking pool (and the command, when there is one, meanwhile).
    async fn sample(mut self) -> (Readers, Stats) {
        let command = match (&self.command, self.source) {
            (_, GpuSource::None) | (None, _) => None,
            (Some(command), source) => Some(run_command(command.clone(), source)),
        };
        let command = async {
            match command {
                Some(command) => Some(command.await),
                None => None,
            }
        };
        let read = tokio::task::spawn_blocking(move || {
            let gpu = self.command.is_none().then(|| self.read_gpu());
            let cpu = read_cpu(&self.proc_dir);
            let mem = read_mem(&self.proc_dir);
            (self, cpu, mem, gpu)
        });
        let (read, from_command) = tokio::join!(read, command);
        let (mut readers, cpu, mem, gpu) = match read {
            Ok(read) => read,
            // A panic while reading is the service's: its supervisor restarts it (01 §7.2).
            Err(err) if err.is_panic() => std::panic::resume_unwind(err.into_panic()),
            // The runtime is shutting down; nothing will read this sample.
            Err(_) => return std::future::pending().await,
        };
        let cpu_percent = match (readers.cpu, cpu) {
            (Some(last), Some(now)) => Some(last.percent_to(now)),
            _ => None,
        };
        readers.cpu = cpu;
        let (ram_used, ram_total) = mem.map_or((0, 0), |mem| (mem.used(), mem.total));
        let gpu = gpu.or(from_command).unwrap_or(GpuStats::None);
        let stats = Stats {
            cpu_percent,
            ram_used,
            ram_total,
            gpu,
            sampled_mono_us: mono_us(),
        };
        (readers, stats)
    }

    /// The GPU's reading, finding the GPU first when this watch has not yet.
    fn read_gpu(&mut self) -> GpuStats {
        let gpu = match &self.gpu {
            Some(gpu) => gpu.clone(),
            None => {
                let gpu = detect(self.source, &self.sys_drm, &self.nvml);
                tracing::debug!("GPU statistics from {gpu:?}");
                self.gpu = Some(gpu.clone());
                gpu
            }
        };
        let read = match &gpu {
            Gpu::None => return GpuStats::None,
            Gpu::Unsupported(name) => return GpuStats::Unsupported { name: name.clone() },
            Gpu::Nvidia { name } => read_nvidia(&self.nvml, name),
            Gpu::Amd { device, name } => read_amd(device, name),
        };
        match read {
            Ok(stats) => {
                self.last_gpu = Some(stats.clone());
                stats
            }
            Err(err) => {
                tracing::debug!("cannot read the GPU: {err}");
                self.last_gpu
                    .clone()
                    .unwrap_or_else(|| GpuStats::Unsupported { name: gpu.name() })
            }
        }
    }
}

/// `CLOCK_MONOTONIC` in microseconds, the clock Skarn's frames and `sampled_mono_us` use.
fn mono_us() -> u64 {
    let now = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    (now.tv_sec.max(0) as u64) * 1_000_000 + (now.tv_nsec.max(0) as u64) / 1000
}

// ---------------------------------------------------------------------------------------------
// CPU and memory
// ---------------------------------------------------------------------------------------------

/// The first line of `/proc/stat`, in clock ticks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct CpuTimes {
    /// `idle + iowait`.
    idle: u64,
    /// `user + nice + system + idle + iowait + irq + softirq + steal` (`guest` and `guest_nice`
    /// are already counted in `user` and `nice`).
    total: u64,
}

impl CpuTimes {
    fn parse(stat: &str) -> Option<CpuTimes> {
        let line = stat.lines().find(|line| line.starts_with("cpu "))?;
        let fields: Vec<u64> = line
            .split_ascii_whitespace()
            .skip(1)
            .take(8)
            .map(|field| field.parse().ok())
            .collect::<Option<_>>()?;
        // Kernels before 2.6.11 had no `steal`; before 2.5.41 no `iowait`: those are 0.
        if fields.len() < 4 {
            return None;
        }
        let field = |i: usize| fields.get(i).copied().unwrap_or(0);
        Some(CpuTimes {
            idle: field(3).saturating_add(field(4)),
            total: fields.iter().fold(0u64, |sum, value| sum.saturating_add(*value)),
        })
    }

    /// The share of the time between `self` and `now` spent busy, in percent. The differences are
    /// taken either way round: the kernel's counters only grow, and a fake `/proc` that alternates
    /// between two files then reads the same load in both directions.
    fn percent_to(self, now: CpuTimes) -> f32 {
        let total = now.total.abs_diff(self.total);
        let idle = now.idle.abs_diff(self.idle).min(total);
        if total == 0 {
            return 0.0;
        }
        ((total - idle) as f64 * 100.0 / total as f64).clamp(0.0, 100.0) as f32
    }
}

fn read_cpu(proc_dir: &Path) -> Option<CpuTimes> {
    let stat = read_small(&proc_dir.join("stat"), 1 << 20)?;
    CpuTimes::parse(&stat)
}

/// `/proc/meminfo`'s two lines that matter, in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Memory {
    total: u64,
    available: u64,
}

impl Memory {
    fn parse(meminfo: &str) -> Option<Memory> {
        let mut total = None;
        let mut available = None;
        // For kernels before 3.14, which have no `MemAvailable`: what `free` estimated then.
        let mut estimate = 0u64;
        for line in meminfo.lines() {
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            let Some(kib) = value
                .split_ascii_whitespace()
                .next()
                .and_then(|v| v.parse::<u64>().ok())
            else {
                continue;
            };
            let bytes = kib.saturating_mul(1024);
            match key {
                "MemTotal" => total = Some(bytes),
                "MemAvailable" => available = Some(bytes),
                "MemFree" | "Buffers" | "Cached" => estimate = estimate.saturating_add(bytes),
                _ => {}
            }
        }
        let total = total?;
        Some(Memory {
            total,
            available: available.unwrap_or(estimate).min(total),
        })
    }

    fn used(&self) -> u64 {
        self.total - self.available
    }
}

fn read_mem(proc_dir: &Path) -> Option<Memory> {
    let meminfo = read_small(&proc_dir.join("meminfo"), 1 << 20)?;
    Memory::parse(&meminfo)
}

/// A text file of at most `limit` bytes (a fake `/proc` is any file the tests name).
fn read_small(path: &Path, limit: u64) -> Option<String> {
    use std::io::Read;
    let mut text = String::new();
    match std::fs::File::open(path).and_then(|file| file.take(limit).read_to_string(&mut text)) {
        Ok(_) => Some(text),
        Err(err) => {
            tracing::debug!("cannot read {}: {err}", path.display());
            None
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The GPU
// ---------------------------------------------------------------------------------------------

/// The GPU a watch reads.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Gpu {
    None,
    Unsupported(String),
    /// NVML's device 0.
    Nvidia {
        name: String,
    },
    /// An amdgpu card's `device` directory.
    Amd {
        device: PathBuf,
        name: String,
    },
}

impl Gpu {
    fn name(&self) -> String {
        match self {
            Gpu::None => String::new(),
            Gpu::Unsupported(name) | Gpu::Nvidia { name } | Gpu::Amd { name, .. } => name.clone(),
        }
    }
}

/// PCI vendor ids.
const VENDOR_NVIDIA: &str = "0x10de";
const VENDOR_AMD: &str = "0x1002";
const VENDOR_INTEL: &str = "0x8086";

/// A DRM card: `cardN` with its `device` directory and PCI vendor.
#[derive(Debug)]
struct Card {
    device: PathBuf,
    vendor: String,
}

/// The cards under `sys_drm` in their number's order (not the connectors, `cardN-DP-1`, nor the
/// render nodes).
fn cards(sys_drm: &Path) -> Vec<Card> {
    let Ok(entries) = std::fs::read_dir(sys_drm) else {
        return Vec::new();
    };
    let mut cards: Vec<(u32, Card)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let number = name.to_str()?.strip_prefix("card")?.parse::<u32>().ok()?;
            let device = entry.path().join("device");
            let vendor = read_small(&device.join("vendor"), 64)?.trim().to_ascii_lowercase();
            Some((number, Card { device, vendor }))
        })
        .collect();
    cards.sort_by_key(|(number, _)| *number);
    cards.into_iter().map(|(_, card)| card).collect()
}

/// The GPU `source` asks for, as this machine has it: NVML's first device, else the first amdgpu
/// card with a load file, else the first card of the wanted vendors, `Unsupported`.
fn detect(source: GpuSource, sys_drm: &Path, nvml: &NvmlCell) -> Gpu {
    let (nvidia, amd) = match source {
        GpuSource::None => return Gpu::None,
        GpuSource::Auto => (true, true),
        GpuSource::Nvidia => (true, false),
        GpuSource::Amd => (false, true),
    };
    if let Some(name) = nvidia.then(|| nvidia_name(nvml)).flatten() {
        return Gpu::Nvidia { name };
    }
    let cards = cards(sys_drm);
    let amdgpu = |card: &&Card| card.vendor == VENDOR_AMD && card.device.join("gpu_busy_percent").is_file();
    if let Some(card) = cards.iter().find(amdgpu).filter(|_| amd) {
        let name = read_small(&card.device.join("product_name"), 4096)
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "AMD GPU".to_owned());
        return Gpu::Amd {
            device: card.device.clone(),
            name: bounded(name),
        };
    }
    let wanted = |card: &&Card| match card.vendor.as_str() {
        VENDOR_NVIDIA => nvidia,
        VENDOR_AMD => amd,
        _ => source == GpuSource::Auto,
    };
    match cards.iter().find(wanted) {
        Some(card) => Gpu::Unsupported(
            match card.vendor.as_str() {
                VENDOR_NVIDIA => "NVIDIA GPU",
                VENDOR_AMD => "AMD GPU",
                VENDOR_INTEL => "Intel GPU",
                _ => "GPU",
            }
            .to_owned(),
        ),
        None => Gpu::None,
    }
}

/// NVML, opened on first use.
fn nvml(cell: &NvmlCell) -> Option<&Nvml> {
    cell.get_or_init(|| match Nvml::init() {
        Ok(nvml) => Some(nvml),
        Err(err) => {
            tracing::debug!("no NVML: {err}");
            None
        }
    })
    .as_ref()
}

/// The name of NVML's first device, when there is one.
fn nvidia_name(cell: &NvmlCell) -> Option<String> {
    let device = nvml(cell)?.device_by_index(0).ok()?;
    Some(bounded(device.name().unwrap_or_else(|_| "NVIDIA GPU".to_owned())))
}

fn read_nvidia(cell: &NvmlCell, name: &str) -> Result<GpuStats, String> {
    let device = nvml(cell)
        .ok_or("NVML is gone")?
        .device_by_index(0)
        .map_err(|err| err.to_string())?;
    let util = device.utilization_rates().map_err(|err| err.to_string())?;
    let memory = device.memory_info().map_err(|err| err.to_string())?;
    Ok(GpuStats::Some {
        name: name.to_owned(),
        util_percent: (util.gpu as f32).clamp(0.0, 100.0),
        vram_used: memory.used.min(memory.total),
        vram_total: memory.total,
        vendor: GpuVendor::Nvidia,
    })
}

fn read_amd(device: &Path, name: &str) -> Result<GpuStats, String> {
    let number = |file: &str| {
        let path = device.join(file);
        read_small(&path, 64)
            .and_then(|text| text.trim().parse::<u64>().ok())
            .ok_or_else(|| format!("no number in {}", path.display()))
    };
    let busy = number("gpu_busy_percent")?;
    let total = number("mem_info_vram_total")?;
    let used = number("mem_info_vram_used")?;
    Ok(GpuStats::Some {
        name: name.to_owned(),
        util_percent: (busy as f32).clamp(0.0, 100.0),
        vram_used: used.min(total),
        vram_total: total,
        vendor: GpuVendor::Amd,
    })
}

/// Runs `SKARN_PANEL_GPU_STATS`'s command once and reads its line; the vendor is the one `source`
/// names (NVIDIA for `auto`: the seam stands in for `nvidia-smi`).
async fn run_command(command: String, source: GpuSource) -> GpuStats {
    let vendor = match source {
        GpuSource::Amd => GpuVendor::Amd,
        _ => GpuVendor::Nvidia,
    };
    let run = async {
        let mut child = tokio::process::Command::new("sh")
            .arg("-c")
            .arg(&command)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|err| format!("cannot run it: {err}"))?;
        let mut output = String::new();
        if let Some(stdout) = child.stdout.take() {
            stdout
                .take(COMMAND_OUTPUT)
                .read_to_string(&mut output)
                .await
                .map_err(|err| format!("cannot read its output: {err}"))?;
        }
        let status = child.wait().await.map_err(|err| err.to_string())?;
        if !status.success() {
            return Err(format!("it failed ({status})"));
        }
        parse_gpu_line(&output).ok_or_else(|| format!("its output {output:?} is not util,used_mib,total_mib"))
    };
    match tokio::time::timeout(COMMAND_PATIENCE, run).await {
        Ok(Ok((util_percent, vram_used, vram_total))) => GpuStats::Some {
            name: "GPU".to_owned(),
            util_percent,
            vram_used,
            vram_total,
            vendor,
        },
        Ok(Err(err)) => {
            tracing::warn!("SKARN_PANEL_GPU_STATS: {err}");
            GpuStats::None
        }
        Err(_) => {
            tracing::warn!("SKARN_PANEL_GPU_STATS: no answer within {COMMAND_PATIENCE:?}");
            GpuStats::None
        }
    }
}

/// `util,used_mib,total_mib` (the first line with anything on it; `nvidia-smi
/// --format=csv,noheader,nounits` puts spaces after the commas) as the load in percent and the
/// memory in bytes.
fn parse_gpu_line(output: &str) -> Option<(f32, u64, u64)> {
    let line = output.lines().map(str::trim).find(|line| !line.is_empty())?;
    let mut fields = line.split(',').map(str::trim);
    let util: f32 = fields.next()?.parse().ok()?;
    let mib = |field: Option<&str>| -> Option<u64> {
        let value: f64 = field?.parse().ok()?;
        (value.is_finite() && value >= 0.0).then(|| (value * 1024.0 * 1024.0).min(u64::MAX as f64) as u64)
    };
    let used = mib(fields.next())?;
    let total = mib(fields.next())?;
    if fields.next().is_some() || !util.is_finite() {
        return None;
    }
    Some((util.clamp(0.0, 100.0), used.min(total), total))
}

/// `name` cut to what the wire allows for it, on a character boundary.
fn bounded(mut name: String) -> String {
    if name.len() > bounds::STRING {
        let mut end = bounds::STRING;
        while !name.is_char_boundary(end) {
            end -= 1;
        }
        name.truncate(end);
    }
    name
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::thread::JoinHandle;

    use skarn_panel_proto::BUILD_ID;
    use skarn_panel_proto::panel::{ImageSizes, SkarnHello, ToHelper, ToSkarn};
    use skarn_panel_proto::testing::{Peer, PeerError};

    use super::*;
    use crate::{BusAddresses, Dirs, Environment, Exit, Seams, serve};

    // Two readings of `/proc/stat`: 400 ticks pass between them, 100 of them idle or waiting.
    const STAT_A: &str = "cpu  1000 0 500 8000 500 0 0 0 0 0\ncpu0 1000 0 500 8000 500 0 0 0 0 0\nintr 1\n";
    const STAT_B: &str = "cpu  1200 0 600 8080 520 0 0 0 0 0\ncpu0 1200 0 600 8080 520 0 0 0 0 0\nintr 2\n";
    const MEMINFO: &str = "MemTotal:       32000000 kB\nMemFree:         1000000 kB\n\
                           MemAvailable:   24000000 kB\nBuffers:             100 kB\n";

    #[test]
    fn cpu_load_is_the_busy_share_between_two_readings() {
        let a = CpuTimes::parse(STAT_A).unwrap();
        let b = CpuTimes::parse(STAT_B).unwrap();
        assert_eq!(
            a,
            CpuTimes {
                idle: 8500,
                total: 10000
            }
        );
        assert_eq!(
            b,
            CpuTimes {
                idle: 8600,
                total: 10400
            }
        );
        assert_eq!(a.percent_to(b), 75.0);
        // A fake `/proc` alternating between the two reads the same load both ways.
        assert_eq!(b.percent_to(a), 75.0);
        assert_eq!(a.percent_to(a), 0.0);
        // Old kernels' short lines still parse; `guest` is not counted twice.
        assert_eq!(CpuTimes::parse("cpu 1 2 3 4\n"), Some(CpuTimes { idle: 4, total: 10 }));
        assert_eq!(
            CpuTimes::parse("cpu 1 0 0 1 0 0 0 0 50 50\n"),
            Some(CpuTimes { idle: 1, total: 2 })
        );
        assert_eq!(CpuTimes::parse("cpu0 1 2 3 4\n"), None);
        assert_eq!(CpuTimes::parse("cpu 1 2 x 4\n"), None);
        assert_eq!(CpuTimes::parse("cpu 1 2\n"), None);
    }

    #[test]
    fn memory_used_is_total_less_available() {
        let memory = Memory::parse(MEMINFO).unwrap();
        assert_eq!(memory.total, 32_000_000 * 1024);
        assert_eq!(memory.used(), 8_000_000 * 1024);
        // Before `MemAvailable`: free, buffers and cache.
        let old = Memory::parse("MemTotal: 100 kB\nMemFree: 10 kB\nBuffers: 5 kB\nCached: 15 kB\n").unwrap();
        assert_eq!(old.used(), 70 * 1024);
        assert_eq!(Memory::parse("MemFree: 10 kB\n"), None);
        // Never more available than there is.
        assert_eq!(Memory::parse("MemTotal: 1 kB\nMemAvailable: 9 kB\n").unwrap().used(), 0);
    }

    #[test]
    fn the_gpu_command_prints_load_and_mebibytes() {
        let mib = 1024 * 1024;
        assert_eq!(parse_gpu_line("42,1024,32768"), Some((42.0, 1024 * mib, 32768 * mib)));
        assert_eq!(
            parse_gpu_line("\n0, 979, 32607\n1, 2, 3\n"),
            Some((0.0, 979 * mib, 32607 * mib))
        );
        assert_eq!(parse_gpu_line("250,40,20"), Some((100.0, 20 * mib, 20 * mib)));
        for bad in ["", "42", "42,1", "42,1,2,3", "x,1,2", "1,-1,2", "NaN,1,2", "1,1,inf"] {
            assert_eq!(parse_gpu_line(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn names_are_cut_on_a_character_boundary() {
        let name = bounded("é".repeat(bounds::STRING));
        assert_eq!(name.len(), bounds::STRING);
        assert_eq!(bounded("RX 7900".into()), "RX 7900");
    }

    /// A `/sys/class/drm` with `cards`: (number, vendor, whether it has amdgpu's files).
    fn sys_drm(cards: &[(u32, &str, bool)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (number, vendor, amdgpu) in cards {
            let device = dir.path().join(format!("card{number}/device"));
            fs::create_dir_all(&device).unwrap();
            fs::write(device.join("vendor"), format!("{vendor}\n")).unwrap();
            if *amdgpu {
                fs::write(device.join("gpu_busy_percent"), "37\n").unwrap();
                fs::write(device.join("mem_info_vram_used"), "1073741824\n").unwrap();
                fs::write(device.join("mem_info_vram_total"), "17179869184\n").unwrap();
                fs::write(device.join("product_name"), "Radeon RX 7800 XT\n").unwrap();
            }
            // A connector, which is not a card.
            fs::create_dir_all(dir.path().join(format!("card{number}-DP-1"))).unwrap();
        }
        dir
    }

    /// A cell that says NVML is not installed, so that no test opens the machine's real one.
    fn no_nvml() -> NvmlCell {
        let cell = NvmlCell::default();
        let _ = cell.set(None);
        cell
    }

    #[test]
    fn amdgpu_is_read_from_its_files() {
        let dir = sys_drm(&[(0, VENDOR_INTEL, false), (1, VENDOR_AMD, true)]);
        let gpu = detect(GpuSource::Auto, dir.path(), &no_nvml());
        let Gpu::Amd { device, name } = &gpu else {
            panic!("{gpu:?}");
        };
        assert_eq!(name, "Radeon RX 7800 XT");
        assert_eq!(device, &dir.path().join("card1/device"));
        assert_eq!(
            read_amd(device, name),
            Ok(GpuStats::Some {
                name: "Radeon RX 7800 XT".into(),
                util_percent: 37.0,
                vram_used: 1 << 30,
                vram_total: 16 << 30,
                vendor: GpuVendor::Amd,
            })
        );
        assert_eq!(detect(GpuSource::Amd, dir.path(), &no_nvml()), gpu);
        assert!(read_amd(&dir.path().join("card0/device"), "x").is_err());
    }

    #[test]
    fn other_gpus_are_unsupported_or_none() {
        let intel = sys_drm(&[(0, VENDOR_INTEL, false)]);
        assert_eq!(
            detect(GpuSource::Auto, intel.path(), &no_nvml()),
            Gpu::Unsupported("Intel GPU".into())
        );
        assert_eq!(detect(GpuSource::Amd, intel.path(), &no_nvml()), Gpu::None);
        assert_eq!(detect(GpuSource::None, intel.path(), &no_nvml()), Gpu::None);
        // An NVIDIA card NVML cannot read (no driver library: nouveau).
        let nvidia = sys_drm(&[(0, VENDOR_NVIDIA, false)]);
        assert_eq!(
            detect(GpuSource::Nvidia, nvidia.path(), &no_nvml()),
            Gpu::Unsupported("NVIDIA GPU".into())
        );
        // An amdgpu card is not NVIDIA's.
        let amd = sys_drm(&[(0, VENDOR_AMD, true)]);
        assert_eq!(detect(GpuSource::Nvidia, amd.path(), &no_nvml()), Gpu::None);
        let empty = tempfile::tempdir().unwrap();
        assert_eq!(detect(GpuSource::Auto, empty.path(), &no_nvml()), Gpu::None);
        assert_eq!(
            detect(GpuSource::Auto, &empty.path().join("missing"), &no_nvml()),
            Gpu::None
        );
    }

    // --- The service, against a fake Skarn ---------------------------------------------------

    fn helper_config(root: &Path, gpu: GpuSource) -> PanelHelperConfig {
        PanelHelperConfig {
            favourites_file: root.join("favourites.json"),
            calculator: Default::default(),
            currency_rates: false,
            weather: None,
            notifications: None,
            clipboard: None,
            wallpaper_folder: root.join("wallpapers"),
            tray: false,
            gpu,
            sandbox: false,
            icon_theme: "breeze".into(),
            lock_on_sleep: false,
            lock_on_logind_request: false,
            network: None,
            bluetooth: None,
        }
    }

    /// The service in a helper core on a thread of its own, with a fake `/proc` and the GPU
    /// command `gpu_command`, and the fake Skarn's end of the link. Real time: the command is a
    /// real process. No bus is named, so nothing here can reach one of the user's.
    struct Helper {
        peer: Peer,
        thread: Option<JoinHandle<Exit>>,
        root: PathBuf,
        _dir: tempfile::TempDir,
    }

    impl Helper {
        fn start(gpu: GpuSource, gpu_command: Option<&str>) -> Helper {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().to_owned();
            let proc_dir = root.join("proc");
            fs::create_dir_all(&proc_dir).unwrap();
            fs::write(proc_dir.join("stat"), STAT_A).unwrap();
            fs::write(proc_dir.join("meminfo"), MEMINFO).unwrap();
            let seams = Seams {
                proc_dir: Some(proc_dir),
                gpu_stats: gpu_command.map(str::to_owned),
                ..Seams::default()
            };
            let env = Environment {
                seams: seams.into(),
                dirs: Dirs {
                    state_root: root.join("state/skarn"),
                    state: root.join("state/skarn/panel"),
                    cache_root: root.join("cache/skarn"),
                    cache: root.join("cache/skarn/panel"),
                    thumbnails: root.join("cache/thumbnails"),
                    qalculate: root.join("data/qalculate"),
                }
                .into(),
                buses: BusAddresses::default(),
            };
            let hello = SkarnHello {
                build: BUILD_ID,
                skarn_pid: std::process::id(),
                config: helper_config(&root, gpu),
                sizes: ImageSizes::default(),
                held_images: Vec::new(),
                locked: false,
                watch: WatchSet::empty(),
            };
            let (mut peer, theirs) = Peer::pair().unwrap();
            peer.set_timeout(Duration::from_secs(10));
            let thread = std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                runtime.block_on(serve(theirs, hello, env, vec![spec()], std::future::pending()))
            });
            let mut helper = Helper {
                peer,
                thread: Some(thread),
                root,
                _dir: dir,
            };
            assert!(matches!(helper.recv(), Some(ToSkarn::Hello(_))));
            helper
        }

        fn recv(&mut self) -> Option<ToSkarn> {
            match self.peer.recv::<ToSkarn>() {
                Ok((msg, _)) => Some(msg),
                Err(PeerError::Timeout) => None,
                Err(err) => panic!("the link broke: {err:?}"),
            }
        }

        /// The next `Stats` upsert, skipping everything else.
        fn stats(&mut self) -> Stats {
            loop {
                if let ToSkarn::Upsert(Object::Stats(stats)) = self.recv().expect("a Stats upsert in time") {
                    return stats;
                }
            }
        }

        /// Whether a `Stats` upsert arrives within `within`.
        fn any_stats(&mut self, within: Duration) -> bool {
            self.peer.set_timeout(within);
            let mut found = false;
            while let Some(msg) = self.recv() {
                found |= matches!(msg, ToSkarn::Upsert(Object::Stats(_)));
            }
            self.peer.set_timeout(Duration::from_secs(10));
            found
        }

        fn send(&self, msg: ToHelper) {
            self.peer.send(&msg, Vec::new()).unwrap();
        }

        fn finish(mut self) {
            self.send(ToHelper::Shutdown);
            assert_eq!(self.thread.take().unwrap().join().unwrap(), Exit::Normal);
        }
    }

    /// 01 §14.2 HLP.7: CPU and RAM from a fake `/proc`, the GPU from `SKARN_PANEL_GPU_STATS`; the
    /// first sample at once with no CPU load yet, the next a second later with one.
    #[test]
    fn samples_come_from_the_fake_proc_and_the_gpu_command() {
        let mut helper = Helper::start(GpuSource::Auto, Some("echo 42,1024,32768"));
        helper.send(ToHelper::Watch(WatchSet::STATS));
        let first = helper.stats();
        assert_eq!(first.cpu_percent, None, "the CPU needs two readings");
        assert_eq!(first.ram_total, 32_000_000 * 1024);
        assert_eq!(first.ram_used, 8_000_000 * 1024);
        assert_eq!(
            first.gpu,
            GpuStats::Some {
                name: "GPU".into(),
                util_percent: 42.0,
                vram_used: 1024 << 20,
                vram_total: 32768 << 20,
                vendor: GpuVendor::Nvidia,
            }
        );
        fs::write(helper.root.join("proc/stat"), STAT_B).unwrap();
        let second = helper.stats();
        assert_eq!(second.cpu_percent, Some(75.0));
        assert!(
            second.sampled_mono_us >= first.sampled_mono_us + 900_000,
            "{} then {}",
            first.sampled_mono_us,
            second.sampled_mono_us
        );
        helper.finish();
    }

    /// 01 §14.2 HLP.7: nothing is read or sent before the watch starts, and no upsert follows its
    /// end; a new watch starts afresh (the CPU's first reading again).
    #[test]
    fn sampling_happens_only_while_watched() {
        let mut helper = Helper::start(GpuSource::None, None);
        assert!(!helper.any_stats(Duration::from_millis(1500)), "not watched yet");
        helper.send(ToHelper::Watch(WatchSet::STATS | WatchSet::WEATHER));
        let first = helper.stats();
        assert_eq!(first.gpu, GpuStats::None, "`gpu = \"none\"`");
        assert_eq!(first.cpu_percent, None);
        assert_eq!(helper.stats().cpu_percent, Some(0.0), "the same reading twice: idle");
        // Another bit of the watch changing keeps the samples coming.
        helper.send(ToHelper::Watch(WatchSet::STATS));
        helper.stats();
        helper.send(ToHelper::Watch(WatchSet::WEATHER));
        // A batch already on its way when the watch ended may still arrive; nothing after it.
        helper.any_stats(Duration::from_millis(100));
        assert!(
            !helper.any_stats(Duration::from_millis(2500)),
            "no upsert after the watch ended"
        );
        helper.send(ToHelper::Watch(WatchSet::STATS));
        assert_eq!(helper.stats().cpu_percent, None, "a new watch starts afresh");
        helper.finish();
    }

    /// A command that fails, prints nonsense or hangs gives samples without a GPU; the hang holds
    /// a sample back no longer than [`COMMAND_PATIENCE`].
    #[test]
    fn a_broken_gpu_command_means_no_gpu() {
        for command in ["exit 3", "echo nonsense", "sleep 30"] {
            let mut helper = Helper::start(GpuSource::Auto, Some(command));
            helper.send(ToHelper::Watch(WatchSet::STATS));
            let stats = helper.stats();
            assert_eq!(stats.gpu, GpuStats::None, "{command}");
            assert_eq!(stats.ram_total, 32_000_000 * 1024, "{command}");
            helper.finish();
        }
    }

    /// A reload that changes `[panel.system_monitor] gpu` applies to the watch in progress.
    #[test]
    fn a_new_gpu_source_applies_at_once() {
        let mut helper = Helper::start(GpuSource::Amd, Some("echo 5,1,2"));
        helper.send(ToHelper::Watch(WatchSet::STATS));
        assert!(matches!(
            helper.stats().gpu,
            GpuStats::Some {
                vendor: GpuVendor::Amd,
                ..
            }
        ));
        let mut config = helper_config(&helper.root, GpuSource::None);
        helper.send(ToHelper::Config(config.clone()));
        let none = std::iter::repeat_with(|| helper.stats().gpu)
            .take(5)
            .any(|gpu| gpu == GpuStats::None);
        assert!(none, "`gpu = \"none\"` after the reload");
        config.gpu = GpuSource::Nvidia;
        helper.send(ToHelper::Config(config));
        let nvidia = std::iter::repeat_with(|| helper.stats().gpu).take(5).any(|gpu| {
            matches!(
                gpu,
                GpuStats::Some {
                    vendor: GpuVendor::Nvidia,
                    ..
                }
            )
        });
        assert!(nvidia, "`gpu = \"nvidia\"` after the second reload");
        helper.finish();
    }
}
