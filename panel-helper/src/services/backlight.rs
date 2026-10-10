//! The backlight of a built-in screen (`Req::Brightness`, the `brightness` action): read from
//! `/sys/class/backlight` and set through logind's `Session.SetBrightness`, which lets the session
//! on the seat change it without privileges or a udev rule. The power service answers it, since
//! it holds logind's proxies already.
//!
//! The device is the one desktops pick: a `firmware` interface before a `platform` one before a
//! `raw` one (the GPU driver's, whose scale is often not the panel's), by name within a kind. A
//! machine without one (a desktop with external monitors) answers `Unavailable`. A step never
//! takes a panel to 0, which on many turns the light off; setting 0 outright still does.

use std::path::{Path, PathBuf};

use skarn_panel_proto::panel::BrightnessChange;

/// Where the kernel lists the backlights.
pub const SYS_BACKLIGHT: &str = "/sys/class/backlight";

/// A backlight and its level.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Backlight {
    /// The device's name under `/sys/class/backlight`, as `SetBrightness` takes it.
    pub name: String,
    pub brightness: u32,
    pub max: u32,
}

/// The rank of a backlight's `type`: lower is preferred.
fn rank(kind: &str) -> u8 {
    match kind.trim() {
        "firmware" => 0,
        "platform" => 1,
        "raw" => 2,
        _ => 3,
    }
}

/// The backlight to change among those in `dir`, if any has a usable range.
pub fn find(dir: &Path) -> Option<Backlight> {
    let read = |path: PathBuf| std::fs::read_to_string(path).ok();
    let number = |path: PathBuf| read(path).and_then(|text| text.trim().parse::<u32>().ok());
    let mut found: Vec<(u8, Backlight)> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            let name = entry.file_name().into_string().ok()?;
            let max = number(path.join("max_brightness")).filter(|max| *max > 0)?;
            let brightness = number(path.join("brightness"))?.min(max);
            let kind = read(path.join("type")).unwrap_or_default();
            Some((rank(&kind), Backlight { name, brightness, max }))
        })
        .collect();
    found.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.name.cmp(&b.1.name)));
    found.into_iter().next().map(|(_, backlight)| backlight)
}

/// The level `change` takes `backlight` to: a step moves at least one unit and stops at 1, a
/// percentage is rounded to the nearest unit.
pub fn target(backlight: &Backlight, change: BrightnessChange) -> u32 {
    let max = i64::from(backlight.max);
    let current = i64::from(backlight.brightness);
    let level = match change {
        BrightnessChange::By(step) => {
            let delta = (i64::from(step) * max + i64::from(step.signum()) * 50) / 100;
            let delta = if delta == 0 { i64::from(step.signum()) } else { delta };
            (current + delta).clamp(1.min(current), max)
        }
        BrightnessChange::To(percent) => (i64::from(percent.min(100)) * max + 50) / 100,
    };
    level as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(dir: &Path, name: &str, kind: Option<&str>, brightness: u32, max: u32) {
        let path = dir.join(name);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("brightness"), format!("{brightness}\n")).unwrap();
        std::fs::write(path.join("max_brightness"), format!("{max}\n")).unwrap();
        if let Some(kind) = kind {
            std::fs::write(path.join("type"), format!("{kind}\n")).unwrap();
        }
    }

    #[test]
    fn firmware_comes_before_platform_before_raw() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(find(dir.path()), None);
        device(dir.path(), "nvidia_0", Some("raw"), 10, 100);
        assert_eq!(find(dir.path()).unwrap().name, "nvidia_0");
        device(dir.path(), "intel_backlight", Some("platform"), 300, 1000);
        assert_eq!(find(dir.path()).unwrap().name, "intel_backlight");
        device(dir.path(), "acpi_video0", Some("firmware"), 5, 15);
        assert_eq!(
            find(dir.path()),
            Some(Backlight {
                name: "acpi_video0".into(),
                brightness: 5,
                max: 15,
            })
        );
        // A device without a range is no backlight to set.
        device(dir.path(), "broken", Some("firmware"), 0, 0);
        assert_eq!(find(dir.path()).unwrap().name, "acpi_video0");
        assert_eq!(find(&dir.path().join("missing")), None);
    }

    #[test]
    fn steps_move_and_stop_at_one() {
        let light = |brightness, max| Backlight {
            name: "b".into(),
            brightness,
            max,
        };
        assert_eq!(target(&light(500, 1000), BrightnessChange::By(5)), 550);
        assert_eq!(target(&light(500, 1000), BrightnessChange::By(-5)), 450);
        assert_eq!(target(&light(980, 1000), BrightnessChange::By(5)), 1000);
        assert_eq!(target(&light(20, 1000), BrightnessChange::By(-5)), 1);
        // A coarse scale still moves a unit per step.
        assert_eq!(target(&light(3, 7), BrightnessChange::By(5)), 4);
        assert_eq!(target(&light(3, 7), BrightnessChange::By(-5)), 2);
        assert_eq!(target(&light(1, 7), BrightnessChange::By(-5)), 1);
        // Off stays off on a step down, and comes on with a step up.
        assert_eq!(target(&light(0, 7), BrightnessChange::By(-5)), 0);
        assert_eq!(target(&light(0, 7), BrightnessChange::By(5)), 1);
        assert_eq!(target(&light(500, 1000), BrightnessChange::To(40)), 400);
        assert_eq!(target(&light(500, 1000), BrightnessChange::To(0)), 0);
        assert_eq!(target(&light(3, 7), BrightnessChange::To(50)), 4);
    }
}
