//! The panel's counters, which the headless test socket's `panel-stats` verb answers with (04
//! §2.2.1, contract A13, A30).
//!
//! The struct exists whole before the packages that count (A30): KIT.7 moves `timer_wakeups`,
//! `layouts`, `rasters`, `frames` and `last_damage`, CORE.2 the link's `packets_in`,
//! `packets_out` and `max_apply_us`; `enabled`, `images` and the helpers' process and service
//! states are filled in when the verb answers (from `Panel.enabled`, KIT.3's image store and
//! `panel_status()`). Counting is a few integer increments in every build, so the tests measure
//! the binary that ships. The counters run from Skarn's start and are never reset: tests take
//! deltas.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use smithay::utils::Rectangle;

/// What `panel-stats` answers (04 §2.2.1's shape).
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct PanelStats {
    /// `[general] panel` as last applied.
    pub enabled: bool,
    /// Wake-ups of the wall clock's and the shell host's timers.
    pub timer_wakeups: u64,
    /// Panel surfaces laid out.
    pub layouts: u64,
    /// Panel surfaces rasterised.
    pub rasters: u64,
    /// The longest time from the first packet of a turn to its applied `Done`, in microseconds.
    pub max_apply_us: u64,
    /// Frames rendered with the panel, by output name.
    pub frames: BTreeMap<String, u64>,
    /// The panel's damage in each output's last frame, in logical coordinates of the output.
    pub last_damage: BTreeMap<String, Vec<DamageRect>>,
    /// The image store's contents.
    pub images: ImageStats,
    /// Both helpers.
    pub helpers: HelpersStats,
}

impl PanelStats {
    /// Records a turn that took `us` microseconds to apply, keeping the longest.
    pub fn note_apply_us(&mut self, us: u64) {
        self.max_apply_us = self.max_apply_us.max(us);
    }

    /// Records a frame of `output` that damaged `damage` of the panel.
    pub fn note_frame<Kind>(&mut self, output: &str, damage: &[Rectangle<i32, Kind>]) {
        *self.frames.entry(output.to_owned()).or_default() += 1;
        let rects = damage.iter().map(|rect| DamageRect::from(*rect)).collect();
        self.last_damage.insert(output.to_owned(), rects);
    }
}

/// One damaged rectangle: `{"x", "y", "width", "height"}`.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct DamageRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl<Kind> From<Rectangle<i32, Kind>> for DamageRect {
    fn from(rect: Rectangle<i32, Kind>) -> DamageRect {
        DamageRect {
            x: rect.loc.x,
            y: rect.loc.y,
            width: rect.size.w,
            height: rect.size.h,
        }
    }
}

/// `images`: what the image store holds.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct ImageStats {
    pub count: u64,
    pub bytes: u64,
}

/// `helpers`: skarn-panel-helper and skarn-auth.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct HelpersStats {
    pub panel: PanelHelperStats,
    pub auth: AuthHelperStats,
}

/// A helper process's supervisor state (04 §2.2.1).
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum HelperState {
    #[default]
    Disabled,
    Starting,
    Running,
    Restarting,
    Failed,
    Missing,
    Outdated,
}

/// `helpers.panel`: the process and its link, with the rest of 01's `PanelStatus` (A13).
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct PanelHelperStats {
    pub state: HelperState,
    /// `null` while no process runs.
    pub pid: Option<u32>,
    pub restarts: u32,
    /// The version its `Hello` gave; `null` before one came.
    pub version: Option<String>,
    /// Packets read from the link.
    pub packets_in: u64,
    /// Packets written to the link.
    pub packets_out: u64,
    /// Each service's state by name (`"notifications": "owned"`, `"weather": "ok"`, …): `owned`,
    /// `taken:<comm>`, `off`, `ok`, `unavailable:<reason>`.
    pub services: BTreeMap<String, String>,
    /// Each replicated domain's replica by name (`"apps"`, `"notifications"`, …).
    pub domains: BTreeMap<String, DomainStats>,
}

/// One replica in `helpers.panel.domains`: whether its snapshot came, whether it is stale since
/// the helper restarted, and how many objects it holds.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct DomainStats {
    pub synced: bool,
    pub stale: bool,
    pub objects: u64,
}

/// `helpers.auth`: the process.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct AuthHelperStats {
    pub state: HelperState,
    /// `null` while no process runs.
    pub pid: Option<u32>,
    pub restarts: u32,
    /// The version its `Hello` gave; `null` before one came.
    pub version: Option<String>,
    /// `"polkit-agent": "registered"`, `"pam": "ready"`, …
    pub services: BTreeMap<String, String>,
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use smithay::utils::Logical;

    use super::*;

    #[test]
    fn the_default_is_04s_shape_with_every_counter_zero() {
        let json = serde_json::to_value(PanelStats::default()).unwrap();
        assert_eq!(
            json,
            json!({
                "enabled": false,
                "timer_wakeups": 0, "layouts": 0, "rasters": 0, "max_apply_us": 0,
                "frames": {}, "last_damage": {},
                "images": {"count": 0, "bytes": 0},
                "helpers": {
                    "panel": {"state": "disabled", "pid": null, "restarts": 0, "version": null,
                              "packets_in": 0, "packets_out": 0, "services": {}, "domains": {}},
                    "auth": {"state": "disabled", "pid": null, "restarts": 0, "version": null, "services": {}}
                }
            })
        );
        let back: PanelStats = serde_json::from_value(json).unwrap();
        assert_eq!(back, PanelStats::default());
    }

    #[test]
    fn counters_move_as_04_says() {
        let mut stats = PanelStats::default();
        stats.note_apply_us(850);
        stats.note_apply_us(12);
        assert_eq!(stats.max_apply_us, 850);
        let damage: [Rectangle<i32, Logical>; 1] = [Rectangle::new((1210, 674).into(), (58, 46).into())];
        stats.note_frame("HEADLESS-1", &damage);
        stats.note_frame("HEADLESS-1", &damage[..0]);
        stats.note_frame("HEADLESS-1", &damage);
        stats.helpers.panel.state = HelperState::Running;
        stats.helpers.panel.pid = Some(4242);
        stats
            .helpers
            .panel
            .services
            .insert("notifications".into(), "owned".into());
        let json = serde_json::to_value(&stats).unwrap();
        assert_eq!(json["frames"], json!({"HEADLESS-1": 3}));
        assert_eq!(
            json["last_damage"],
            json!({"HEADLESS-1": [{"x": 1210, "y": 674, "width": 58, "height": 46}]})
        );
        assert_eq!(json["helpers"]["panel"]["state"], "running");
        assert_eq!(json["helpers"]["panel"]["pid"], 4242);
        assert_eq!(json["helpers"]["panel"]["services"]["notifications"], "owned");
    }
}
