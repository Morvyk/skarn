//! The control centre's system monitor (03 §6.8.4): four speed dials in two columns, CPU over RAM
//! on the left and GPU over VRAM on the right.
//!
//! A dial is a 240 degree arc open at the bottom, its needle and a hub, the percentage in the gap
//! below the hub and the name (with a detail, `12.3 / 31.2 GiB`) under it. The arc is the accent,
//! `neutral` above 60 % and `negative` above 85 % (Q `controlcentre/Dial.qml`). The value eases
//! over 300 ms as the helper's one-second samples arrive.
//!
//! The arc and the needle are both derived from one whole number of degrees of the eased value
//! (KIT.4): a shape is rasterised once per distinct arc, and the shape keys quantise sweeps and
//! needle ends on their own, so two values that round differently would move the arc without the
//! needle or the needle without the arc. From one whole degree they change together, and an
//! ease draws at most 240 arcs.

use skarn_panel_proto::panel::{GpuStats, Stats};

use super::{clock_card::line, Draw, Part};
use crate::{
    decor::Rgba,
    panel::{strings, theme::PanelText, theme::PanelTheme},
    ui::kit::{
        rect,
        shape::{Caps, Paint, Shape},
        time::Motion,
        widget_id, Align, Rect, WidgetId,
    },
};

/// The card's size (03 §6.8.1).
pub const CARD: i32 = 263;
/// The room round the dials.
const PAD: i32 = 10;
/// A dial's arc: its square, its stroke and where it opens.
const DIAL: i32 = 84;
const STROKE: f32 = 8.0;
/// Where the arc starts (clockwise from 12 o'clock: 8 o'clock) and how far it runs.
const START: f32 = 240.0;
pub const SPAN: f32 = 240.0;
/// The needle's length, its width and the hub's diameter.
const NEEDLE: f32 = 26.0;
const NEEDLE_WIDTH: f32 = 3.0;
const HUB: i32 = 10;
/// The percentages above which the arc turns `neutral` and `negative`.
pub const WARNING: f32 = 60.0;
pub const CRITICAL: f32 = 85.0;

/// The card's fill.
const CARD_ID: WidgetId = widget_id("control-centre/monitor");

/// The four dials, in the order the keyboard and the anchors walk them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Dial {
    Cpu,
    Ram,
    Gpu,
    Vram,
}

impl Dial {
    #[cfg_attr(not(test), allow(dead_code))]
    pub const ALL: [Dial; 4] = [Dial::Cpu, Dial::Ram, Dial::Gpu, Dial::Vram];

    /// Its label under the dial, and the anchor's name.
    pub fn label(self) -> &'static str {
        match self {
            Dial::Cpu => "CPU",
            Dial::Ram => "RAM",
            Dial::Gpu => "GPU",
            Dial::Vram => "VRAM",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Dial::Cpu => "cpu",
            Dial::Ram => "ram",
            Dial::Gpu => "gpu",
            Dial::Vram => "vram",
        }
    }

    pub fn widget(self) -> WidgetId {
        match self {
            Dial::Cpu => widget_id("control-centre/dial/cpu"),
            Dial::Ram => widget_id("control-centre/dial/ram"),
            Dial::Gpu => widget_id("control-centre/dial/gpu"),
            Dial::Vram => widget_id("control-centre/dial/vram"),
        }
    }

    /// Its column and row in the card.
    fn cell(self) -> (i32, i32) {
        match self {
            Dial::Cpu => (0, 0),
            Dial::Ram => (0, 1),
            Dial::Gpu => (1, 0),
            Dial::Vram => (1, 1),
        }
    }
}

/// What one dial shows.
#[derive(Clone, Debug, PartialEq)]
pub struct Reading {
    /// 0 to 100, or nothing yet (before the first sample, without a GPU).
    pub percent: Option<f32>,
    pub detail: Option<String>,
}

/// `bytes` in GiB with one decimal, "12.3".
pub fn gib(bytes: u64) -> String {
    format!("{:.1}", bytes as f64 / f64::from(1u32 << 30))
}

/// The percentage `used` is of `total` (nothing without a total).
fn share(used: u64, total: u64) -> Option<f32> {
    (total > 0).then(|| (used as f64 / total as f64 * 100.0).clamp(0.0, 100.0) as f32)
}

/// What each dial shows of `stats` (the helper's latest sample, or none yet).
pub fn readings(stats: Option<&Stats>) -> [(Dial, Reading); 4] {
    let none = Reading {
        percent: None,
        detail: None,
    };
    let memory = |used: u64, total: u64| Reading {
        percent: share(used, total),
        detail: (total > 0).then(|| strings::memory_detail(&gib(used), &gib(total))),
    };
    let Some(stats) = stats else {
        return [
            (Dial::Cpu, none.clone()),
            (Dial::Ram, none.clone()),
            (
                Dial::Gpu,
                Reading {
                    percent: None,
                    detail: Some(strings::NO_GPU.to_owned()),
                },
            ),
            (Dial::Vram, none),
        ];
    };
    let (gpu, vram) = match &stats.gpu {
        GpuStats::None => (
            Reading {
                percent: None,
                detail: Some(strings::NO_GPU.to_owned()),
            },
            none.clone(),
        ),
        GpuStats::Unsupported { name } => (
            Reading {
                percent: None,
                detail: Some(if name.trim().is_empty() {
                    strings::GPU_UNSUPPORTED.to_owned()
                } else {
                    name.trim().to_owned()
                }),
            },
            none.clone(),
        ),
        GpuStats::Some {
            name,
            util_percent,
            vram_used,
            vram_total,
            ..
        } => (
            Reading {
                percent: Some(util_percent.clamp(0.0, 100.0)),
                detail: Some(name.trim().to_owned()).filter(|name| !name.is_empty()),
            },
            memory(*vram_used, *vram_total),
        ),
    };
    [
        (
            Dial::Cpu,
            Reading {
                percent: stats.cpu_percent.map(|cpu| cpu.clamp(0.0, 100.0)),
                detail: None,
            },
        ),
        (Dial::Ram, memory(stats.ram_used, stats.ram_total)),
        (Dial::Gpu, gpu),
        (Dial::Vram, vram),
    ]
}

/// The colour of an arc showing `percent`: `accent`, above 60 % `neutral`, above 85 % `negative`.
pub fn dial_colour(theme: &PanelTheme, percent: f32) -> Rgba {
    if percent > CRITICAL {
        theme.negative
    } else if percent > WARNING {
        theme.neutral
    } else {
        theme.accent
    }
}

/// The whole degrees of the 240 degree arc that show `fraction` (0 to 1) of it.
pub fn degrees(fraction: f32) -> f32 {
    if fraction > 0.0 {
        (fraction.min(1.0) * SPAN).round()
    } else {
        0.0
    }
}

/// The percentage the arc of `degrees` shows.
pub fn arc_percent(degrees: f32) -> f32 {
    degrees / SPAN * 100.0
}

/// Where the needle ends for an arc of `degrees`, in the dial's square (`side` wide) from its
/// middle: `length` out at the angle the arc has reached (clockwise from 12 o'clock).
pub fn needle_end(side: f32, degrees: f32, length: f32) -> (f32, f32) {
    let angle = (START + degrees).to_radians();
    let middle = side / 2.0;
    (middle + length * angle.sin(), middle - length * angle.cos())
}

/// The dial cells of the card `r`, by column and row: two columns, two rows.
pub fn cell(r: Rect, dial: Dial) -> Rect {
    let (column, row) = dial.cell();
    let w = (r.size.w - 2 * PAD) / 2;
    let h = (r.size.h - 2 * PAD) / 2;
    rect(r.loc.x + PAD + column * w, r.loc.y + PAD + row * h, w, h)
}

/// The card `r` with each dial's reading, the arcs eased.
pub(super) fn draw(d: &mut Draw<'_, '_, '_>, r: Rect, stats: Option<&Stats>) {
    let theme = d.cx.theme;
    let radius = d.ctx.theme.radius as f32;
    d.frame.fill((CARD_ID, 0), r, theme.card, [radius; 4]);
    for (dial, reading) in readings(stats) {
        let id = dial.widget();
        let cell = cell(r, dial);
        let arc = rect(cell.loc.x + (cell.size.w - DIAL) / 2, cell.loc.y + 2, DIAL, DIAL);
        let target = reading.percent.map_or(0.0, |percent| percent / 100.0);
        let eased = d.anim.value((id, 0), target, Motion::DIAL, d.now);
        let shown = degrees(eased);
        let colour = dial_colour(theme, arc_percent(shown));
        let track = Shape::Arc {
            start: START,
            sweep: SPAN,
            width: STROKE,
            caps: Caps::Round,
            paint: Paint::Solid(theme.divider),
        };
        d.frame.shape((id, 0), arc, track);
        let value = Shape::Arc {
            start: START,
            sweep: shown,
            width: STROKE,
            caps: Caps::Round,
            paint: Paint::Solid(colour),
        };
        d.frame.shape((id, 1), arc, value);
        let middle = DIAL as f32 / 2.0;
        let end = needle_end(DIAL as f32, shown, NEEDLE);
        d.frame.shape(
            (id, 2),
            arc,
            Shape::Line {
                a: (middle, middle),
                b: end,
                width: NEEDLE_WIDTH,
                paint: Paint::Solid(theme.text),
            },
        );
        let hub = rect(arc.loc.x + (DIAL - HUB) / 2, arc.loc.y + (DIAL - HUB) / 2, HUB, HUB);
        d.frame.shape(
            (id, 3),
            hub,
            Shape::Disc {
                paint: Paint::Solid(theme.text),
            },
        );

        let strong = theme.font(PanelText::Strong);
        let caption = theme.font(PanelText::Caption);
        let percent = match reading.percent {
            Some(percent) => strings::dial_percent(percent),
            None => strings::DIAL_NONE.to_owned(),
        };
        d.frame.text(
            (id, 4),
            rect(arc.loc.x, arc.loc.y + DIAL / 2 + 14, DIAL, line(strong)),
            &percent,
            strong,
            theme.text,
            Align::Centre,
        );
        let below = arc.loc.y + DIAL + 2;
        d.frame.text(
            (id, 5),
            rect(cell.loc.x, below, cell.size.w, line(caption)),
            dial.label(),
            caption,
            theme.text,
            Align::Centre,
        );
        d.frame.text(
            (id, 6),
            rect(cell.loc.x + 4, below + line(caption), cell.size.w - 8, line(caption)),
            reading.detail.as_deref().unwrap_or_default(),
            caption,
            theme.subtext,
            Align::Centre,
        );
        d.parts.insert(id, Part::Dial(dial));
    }
}

#[cfg(test)]
mod tests {
    use skarn_panel_proto::panel::GpuVendor;

    use super::*;

    fn stats(cpu: Option<f32>, gpu: GpuStats) -> Stats {
        Stats {
            cpu_percent: cpu,
            ram_used: 12_884_901_888,
            ram_total: 33_501_757_440,
            gpu,
            sampled_mono_us: 1,
        }
    }

    #[test]
    fn dial_colour_thresholds() {
        let theme = PanelTheme::default();
        assert_eq!(dial_colour(&theme, 0.0), theme.accent);
        assert_eq!(dial_colour(&theme, 60.0), theme.accent, "above 60 %, not at it");
        assert_eq!(dial_colour(&theme, 60.1), theme.neutral);
        assert_eq!(dial_colour(&theme, 85.0), theme.neutral, "above 85 %, not at it");
        assert_eq!(dial_colour(&theme, 85.1), theme.negative);
        assert_eq!(dial_colour(&theme, 100.0), theme.negative);
    }

    #[test]
    fn the_arc_and_the_needle_come_from_one_whole_degree() {
        // The arc runs over 240 whole degrees whatever the eased value between samples.
        assert_eq!(degrees(0.0), 0.0);
        assert_eq!(degrees(1.0), 240.0);
        assert_eq!(degrees(1.7), 240.0);
        assert_eq!(degrees(-1.0), 0.0);
        assert_eq!(degrees(f32::NAN), 0.0);
        assert_eq!(degrees(0.5), 120.0);
        // Two values that round to one degree share both the arc and the needle.
        assert_eq!(degrees(0.5001), degrees(0.5002));
        assert_eq!(
            needle_end(84.0, degrees(0.5001), 26.0),
            needle_end(84.0, degrees(0.5002), 26.0)
        );
        // At empty the needle points to 8 o'clock, at half to 12, at full to 4.
        let (x, y) = needle_end(84.0, 0.0, 26.0);
        assert!(x < 42.0 && y > 42.0, "{x}, {y}");
        let (x, y) = needle_end(84.0, 120.0, 26.0);
        assert!((x - 42.0).abs() < 1e-3 && (y - 16.0).abs() < 1e-3, "{x}, {y}");
        let (x, y) = needle_end(84.0, 240.0, 26.0);
        assert!(x > 42.0 && y > 42.0, "{x}, {y}");
        assert_eq!(arc_percent(120.0), 50.0);
    }

    #[test]
    fn readings_show_the_percentages_and_the_gpu_or_its_absence() {
        let all: Vec<(Dial, Option<f32>, Option<String>)> = readings(Some(&stats(
            Some(42.0),
            GpuStats::Some {
                name: "RTX 3080".into(),
                util_percent: 91.0,
                vram_used: 4_294_967_296,
                vram_total: 10_737_418_240,
                vendor: GpuVendor::Nvidia,
            },
        )))
        .into_iter()
        .map(|(dial, reading)| (dial, reading.percent, reading.detail))
        .collect();
        assert_eq!(all[0], (Dial::Cpu, Some(42.0), None));
        assert_eq!(all[1].0, Dial::Ram);
        assert!((all[1].1.unwrap() - 38.46).abs() < 0.01);
        assert_eq!(all[1].2.as_deref(), Some("12.0 / 31.2 GiB"));
        assert_eq!(all[2], (Dial::Gpu, Some(91.0), Some("RTX 3080".to_owned())));
        assert_eq!(all[3].2.as_deref(), Some("4.0 / 10.0 GiB"));

        // The first sample has no CPU reading yet; without a GPU the dials say so.
        let bare = readings(Some(&stats(None, GpuStats::None)));
        assert_eq!(bare[0].1.percent, None);
        assert_eq!(
            bare[2].1,
            Reading {
                percent: None,
                detail: Some("No GPU".into())
            }
        );
        assert_eq!(bare[3].1.percent, None);
        // Before any sample at all.
        let empty = readings(None);
        assert!(empty.iter().all(|(_, reading)| reading.percent.is_none()));
        assert_eq!(empty[2].1.detail.as_deref(), Some("No GPU"));
        assert_eq!(gib(0), "0.0");
        assert_eq!(gib(1 << 30), "1.0");
    }

    #[test]
    fn the_dials_are_two_columns_left_cpu_over_ram_right_gpu_over_vram() {
        let card = rect(0, 0, CARD, CARD);
        let at = |dial| cell(card, dial);
        assert_eq!(at(Dial::Cpu).loc.x, at(Dial::Ram).loc.x);
        assert_eq!(at(Dial::Gpu).loc.x, at(Dial::Vram).loc.x);
        assert!(at(Dial::Cpu).loc.x < at(Dial::Gpu).loc.x);
        assert!(at(Dial::Cpu).loc.y < at(Dial::Ram).loc.y);
        assert_eq!(at(Dial::Cpu).loc.y, at(Dial::Gpu).loc.y);
        for dial in Dial::ALL {
            let cell = at(dial);
            assert!(cell.loc.x >= 0 && cell.loc.x + cell.size.w <= CARD);
            assert!(cell.loc.y >= 0 && cell.loc.y + cell.size.h <= CARD);
        }
    }
}
