//! Damage and frame accounting: what every render of an output cost, and why it ran.
//!
//! One [`DamageStats`] lives in each output's [`SurfaceData`](super::surface::SurfaceData) and is
//! fed by [`Skarn::render_surface`](crate::state::Skarn) (the render), the page flip
//! ([`DamageStats::flipped`]) and the scheduler's wake-ups. Counting is a few integer additions
//! per frame in every build, so the figures are those of the binary that ships. They answer the
//! test socket's `damage-stats` verb (`crate::backend::testctl`) and, one line per frame, the
//! `skarn::damage` log target:
//!
//! ```text
//! RUST_LOG=skarn::damage=debug skarn
//! ```
//!
//! Each line says what the frame was (`primary`: the primary plane was painted, `scanout`: a
//! client buffer went on it directly, `planes`: only overlay or cursor planes changed, `empty`:
//! nothing to show, no frame queued), the damage the primary plane was painted with (physical
//! pixels of the output, as the fraction of the output they cover), the pixels the renderer's
//! scissors covered per pass, and whether the pointer sat on the cursor plane. Lines come at most
//! [`LOG_INTERVAL`] apart with the count of those left out, so a session can be recorded without
//! the log drowning in pointer motion; `RUST_LOG=skarn::damage=trace` writes every frame.

use std::time::{Duration, Instant};

use serde::Serialize;
use smithay::{
    backend::renderer::{
        element::{Element, Id},
        utils::CommitCounter,
    },
    utils::{Physical, Rectangle, Scale},
};

use super::render_elements::SkarnRenderElement;
use crate::{panel::stats::DamageRect, render::RenderStats};

/// The shortest time between two log lines (the ones in between are counted, not written).
pub const LOG_INTERVAL: Duration = Duration::from_millis(100);

/// How many of a frame's rectangles are kept in [`DamageStats::last_rects`] and written to the log.
pub const MAX_RECTS: usize = 16;

/// Why a render ran.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wake {
    /// A repaint was requested and nothing was in flight (commit, pointer, window change).
    Repaint,
    /// The render a fraction of a frame after a page flip, for whatever changed while it was in
    /// flight.
    AfterFlip,
    /// A timer for something that changes with time (an animated cursor, a commit deadline, a
    /// panel animation).
    Animation,
    /// The retry of a failed render.
    Retry,
}

impl Wake {
    fn name(self) -> &'static str {
        match self {
            Wake::Repaint => "repaint",
            Wake::AfterFlip => "after-flip",
            Wake::Animation => "animation",
            Wake::Retry => "retry",
        }
    }
}

/// What the primary plane did in a frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Primary {
    /// Nothing was drawn or changed on the primary plane.
    Untouched,
    /// The swapchain buffer was painted (the damage says where).
    Painted,
    /// A client buffer is scanned out directly.
    Scanout,
}

/// What a sink says of a frame it rendered, for the accounting.
#[derive(Clone, Debug)]
pub struct PlaneUse {
    pub primary: Primary,
    /// The primary plane's painted regions, physical pixels.
    pub damage: Vec<Rectangle<i32, Physical>>,
    /// Elements on overlay planes.
    pub overlays: usize,
    /// The pointer went on the cursor plane.
    pub cursor_plane: bool,
}

impl PlaneUse {
    /// A sink without planes that painted `damage`.
    pub fn painted(damage: Vec<Rectangle<i32, Physical>>) -> PlaneUse {
        PlaneUse {
            primary: if damage.is_empty() {
                Primary::Untouched
            } else {
                Primary::Painted
            },
            damage,
            overlays: 0,
            cursor_plane: false,
        }
    }

    /// Nothing was drawn.
    pub fn none() -> PlaneUse {
        PlaneUse::painted(Vec::new())
    }
}

/// Draws and covered pixels of one pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct PassCounts {
    pub draws: u64,
    pub area: u64,
}

impl PassCounts {
    fn add(&mut self, other: PassCounts) {
        self.draws += other.draws;
        self.area += other.area;
    }
}

/// The renderer's scissored work, per pass ([`RenderStats`] in the counters' shape).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Scissored {
    pub clear: PassCounts,
    pub solid: PassCounts,
    pub texture: PassCounts,
    pub shadow: PassCounts,
    /// The composites of blurred backdrops (EFX.6): what the display frame spent on them.
    pub backdrop: PassCounts,
    /// The blur chains' own passes (they run in the turn's jobs, before the frame, into the
    /// backdrops' private images: pixels of those images, not of the output).
    pub blur: PassCounts,
    /// Every pass together.
    pub total: PassCounts,
}

impl Scissored {
    /// The figures of one render.
    pub fn from_render(stats: &RenderStats) -> Scissored {
        let count = |pass: crate::render::PassStats| PassCounts {
            draws: pass.draws,
            area: pass.area,
        };
        let total = stats.total();
        Scissored {
            clear: count(stats.clear),
            solid: count(stats.solid),
            texture: count(stats.texture),
            shadow: count(stats.shadow),
            backdrop: count(stats.backdrop),
            blur: count(stats.blur),
            total: count(total),
        }
    }

    /// Adds the blur chains' passes of the turn's jobs (`chains`, taken between the jobs and the
    /// frame): they run before the frame but are the frame's cost. The jobs' other draws (the
    /// scene painted into each backdrop's private image) are not counted here: they are not
    /// pixels of the output.
    pub fn with_chains(mut self, chains: &RenderStats) -> Scissored {
        let blur = PassCounts {
            draws: chains.blur.draws,
            area: chains.blur.area,
        };
        self.blur.add(blur);
        self.total.add(blur);
        self
    }

    fn add(&mut self, other: &Scissored) {
        self.clear.add(other.clear);
        self.solid.add(other.solid);
        self.texture.add(other.texture);
        self.shadow.add(other.shadow);
        self.backdrop.add(other.backdrop);
        self.blur.add(other.blur);
        self.total.add(other.total);
    }
}

/// Renders started, by why.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Wakeups {
    pub repaint: u64,
    pub after_flip: u64,
    pub animation: u64,
    pub retry: u64,
    /// Renders that came while a flip was still in flight and waited for it.
    pub deferred: u64,
    /// Page flips (or, headless, the frame timer) that retired a frame.
    pub flip: u64,
}

/// One output's counters. They run from the output's creation; a test takes deltas or resets them.
#[derive(Clone, Debug, Default, Serialize)]
pub struct DamageStats {
    /// The output's size in physical pixels, as of the last render.
    pub output_px: u64,
    /// Renders that got as far as building the element list.
    pub renders: u64,
    /// Renders that produced a frame to queue.
    pub frames_rendered: u64,
    /// Frames handed to the display (queued).
    pub frames_submitted: u64,
    /// Renders with nothing to show: no frame queued.
    pub empty_frames: u64,
    /// Frames whose primary plane was painted.
    pub primary_frames: u64,
    /// Frames with a client buffer scanned out on the primary plane.
    pub scanout_frames: u64,
    /// Frames queued without touching the primary plane (a cursor or overlay plane moved).
    pub plane_only_frames: u64,
    /// Frames that carried the pointer on the cursor plane.
    pub cursor_plane_frames: u64,
    /// The primary plane's painted area over all frames, in pixels.
    pub damage_px_total: u64,
    /// The largest painted area of one frame.
    pub damage_px_max: u64,
    /// The last painted frame's area and rectangles.
    pub damage_px_last: u64,
    pub last_rects: Vec<DamageRect>,
    /// The bounding box of everything painted since the counters began, the pads' pixels aside
    /// (`null` when nothing was).
    pub bounds: Option<DamageRect>,
    /// What the renderer's scissors covered, all frames and the last painted one.
    pub scissored_total: Scissored,
    pub scissored_last: Scissored,
    /// The largest scissored area of one frame.
    pub scissored_px_max: u64,
    pub wakeups: Wakeups,
    #[serde(skip)]
    last_logged: Option<Instant>,
    #[serde(skip)]
    suppressed: u64,
}

/// What one render is written as in the log.
pub struct FrameNote<'a> {
    pub output: &'a str,
    pub output_px: u64,
    pub wake: Wake,
    /// The sink queued a frame.
    pub rendered: bool,
    pub planes: &'a PlaneUse,
    pub scissored: Scissored,
    /// The pointer is on this output with a compositor-drawn or converted image.
    pub pointer: bool,
    /// The elements that changed since the last frame (only kept at trace level).
    pub changed: &'a [String],
}

/// One element of the last frame, as [`ElementWatch`] remembers it.
struct Seen {
    id: Id,
    geometry: Rectangle<i32, Physical>,
    commit: CommitCounter,
}

/// Which elements of the list changed from one frame to the next: where the damage of a frame
/// comes from. Only run at `skarn::damage=trace`, which writes the answer into the frame's line.
#[derive(Default)]
pub struct ElementWatch {
    last: Vec<Seen>,
}

impl ElementWatch {
    /// Notes `elements` (drawn at `scale`) and describes those that appeared, moved or changed
    /// their content since the last call, and those that went.
    pub fn changed(&mut self, elements: &[SkarnRenderElement], scale: Scale<f64>) -> Vec<String> {
        let now: Vec<Seen> = elements
            .iter()
            .map(|element| Seen {
                id: element.id().clone(),
                geometry: element.geometry(scale),
                commit: element.current_commit(),
            })
            .collect();
        let mut changed = Vec::new();
        for (element, seen) in elements.iter().zip(&now) {
            let before = self.last.iter().find(|before| before.id == seen.id);
            let what = match before {
                None => "new",
                Some(before) if before.geometry != seen.geometry => "moved",
                Some(before) if before.commit != seen.commit => "content",
                Some(_) => continue,
            };
            let g = seen.geometry;
            changed.push(format!(
                "{} {what} {},{} {}x{}",
                variant(element),
                g.loc.x,
                g.loc.y,
                g.size.w,
                g.size.h
            ));
        }
        for before in &self.last {
            if !now.iter().any(|seen| seen.id == before.id) {
                let g = before.geometry;
                changed.push(format!("gone {},{} {}x{}", g.loc.x, g.loc.y, g.size.w, g.size.h));
            }
        }
        self.last = now;
        changed
    }
}

/// The kind of an element, for the log.
fn variant(element: &SkarnRenderElement) -> &'static str {
    match element {
        SkarnRenderElement::Surface(_) => "surface",
        SkarnRenderElement::Texture(_) => "texture",
        SkarnRenderElement::Solid(_) => "solid",
        SkarnRenderElement::Thumbnail(_) => "thumbnail",
        SkarnRenderElement::Physical(_) => "picture",
        SkarnRenderElement::Shadow(_) => "shadow",
        SkarnRenderElement::Backdrop(_) => "backdrop",
        SkarnRenderElement::Pad(_) => "pad",
        SkarnRenderElement::Animated(_) => "animated",
        SkarnRenderElement::_GenericCatcher(_) => "other",
    }
}

/// The area of `rects`, which the damage tracker gives without overlaps.
fn area(rects: &[Rectangle<i32, Physical>]) -> u64 {
    rects
        .iter()
        .map(|rect| u64::try_from(rect.size.w.max(0)).unwrap_or(0) * u64::try_from(rect.size.h.max(0)).unwrap_or(0))
        .sum()
}

impl DamageStats {
    /// Records a render that built its element list: what it drew and why it ran.
    pub fn render(&mut self, note: &FrameNote<'_>) {
        self.output_px = note.output_px;
        self.renders += 1;
        match note.wake {
            Wake::Repaint => self.wakeups.repaint += 1,
            Wake::AfterFlip => self.wakeups.after_flip += 1,
            Wake::Animation => self.wakeups.animation += 1,
            Wake::Retry => self.wakeups.retry += 1,
        }
        let kind = if !note.rendered {
            self.empty_frames += 1;
            "empty"
        } else {
            self.frames_rendered += 1;
            if note.planes.cursor_plane {
                self.cursor_plane_frames += 1;
            }
            match note.planes.primary {
                Primary::Painted => {
                    self.primary_frames += 1;
                    let painted = area(&note.planes.damage);
                    self.damage_px_total += painted;
                    self.damage_px_max = self.damage_px_max.max(painted);
                    self.damage_px_last = painted;
                    self.last_rects = note
                        .planes
                        .damage
                        .iter()
                        .take(MAX_RECTS)
                        .map(|rect| DamageRect::from(*rect))
                        .collect();
                    // Not the pixels of the pads that keep the tracker's z-indices still
                    // ([`crate::backend::padding`]): they are damaged where they move and say nothing
                    // of where the frame drew.
                    for rect in note.planes.damage.iter().filter(|rect| rect.size.w * rect.size.h > 4) {
                        self.grow_bounds(rect);
                    }
                    self.scissored_last = note.scissored;
                    self.scissored_px_max = self.scissored_px_max.max(note.scissored.total.area);
                    "primary"
                }
                Primary::Scanout => {
                    self.scanout_frames += 1;
                    "scanout"
                }
                Primary::Untouched => {
                    self.plane_only_frames += 1;
                    "planes"
                }
            }
        };
        self.scissored_total.add(&note.scissored);
        self.log(kind, note);
    }

    /// Grows [`DamageStats::bounds`] to hold `rect`.
    fn grow_bounds(&mut self, rect: &Rectangle<i32, Physical>) {
        let (x1, y1) = (rect.loc.x + rect.size.w, rect.loc.y + rect.size.h);
        self.bounds = Some(match self.bounds {
            None => DamageRect::from(*rect),
            Some(old) => {
                let (x0, y0) = (old.x.min(rect.loc.x), old.y.min(rect.loc.y));
                let (x1, y1) = ((old.x + old.width).max(x1), (old.y + old.height).max(y1));
                DamageRect {
                    x: x0,
                    y: y0,
                    width: x1 - x0,
                    height: y1 - y0,
                }
            }
        });
    }

    /// Records a frame handed to the display.
    pub fn submitted(&mut self) {
        self.frames_submitted += 1;
    }

    /// Records a page flip (or the headless frame timer) that retired a frame.
    pub fn flipped(&mut self) {
        self.wakeups.flip += 1;
    }

    /// Zeroes the counters (`damage-stats` with `reset`), keeping the log's rate limit.
    pub fn reset(&mut self) {
        *self = DamageStats {
            output_px: self.output_px,
            last_logged: self.last_logged,
            ..DamageStats::default()
        };
    }

    /// The per-frame log line, at most every [`LOG_INTERVAL`].
    fn log(&mut self, kind: &'static str, note: &FrameNote<'_>) {
        if !tracing::enabled!(target: "skarn::damage", tracing::Level::DEBUG) {
            return;
        }
        let now = Instant::now();
        // `skarn::damage=trace` writes every frame; `debug` at most one line every LOG_INTERVAL.
        let unlimited = tracing::enabled!(target: "skarn::damage", tracing::Level::TRACE);
        if !unlimited
            && self
                .last_logged
                .is_some_and(|last| now.duration_since(last) < LOG_INTERVAL)
        {
            self.suppressed += 1;
            return;
        }
        self.last_logged = Some(now);
        let painted = area(&note.planes.damage);
        let percent = if note.output_px == 0 {
            0.0
        } else {
            painted as f64 * 100.0 / note.output_px as f64
        };
        let rects: Vec<String> = note
            .planes
            .damage
            .iter()
            .take(8)
            .map(|rect| format!("{},{} {}x{}", rect.loc.x, rect.loc.y, rect.size.w, rect.size.h))
            .collect();
        tracing::debug!(
            target: "skarn::damage",
            output = note.output,
            wake = note.wake.name(),
            frame = kind,
            rects = note.planes.damage.len(),
            damage_px = painted,
            damage_percent = format_args!("{percent:.3}"),
            scissored_px = note.scissored.total.area,
            draws = note.scissored.total.draws,
            backdrop_px = note.scissored.backdrop.area,
            blur_px = note.scissored.blur.area,
            overlays = note.planes.overlays,
            pointer = note.pointer,
            cursor_plane = note.planes.cursor_plane,
            skipped_lines = self.suppressed,
            damage = %rects.join(" | "),
            changed = %note.changed.iter().take(8).cloned().collect::<Vec<_>>().join(" | "),
            "frame"
        );
        self.suppressed = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Physical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    fn note<'a>(planes: &'a PlaneUse, rendered: bool, scissored: Scissored) -> FrameNote<'a> {
        FrameNote {
            output: "T-1",
            output_px: 1000,
            wake: Wake::Repaint,
            rendered,
            planes,
            scissored,
            pointer: false,
            changed: &[],
        }
    }

    fn scissored(area: u64) -> Scissored {
        Scissored {
            total: PassCounts { draws: 1, area },
            ..Scissored::default()
        }
    }

    #[test]
    fn frames_are_counted_by_what_they_touched() {
        let mut stats = DamageStats::default();
        let painted = PlaneUse::painted(vec![rect(0, 0, 10, 5), rect(20, 0, 5, 5)]);
        stats.render(&note(&painted, true, scissored(75)));
        stats.submitted();
        let nothing = PlaneUse::none();
        stats.render(&note(&nothing, false, Scissored::default()));
        let cursor = PlaneUse {
            cursor_plane: true,
            ..PlaneUse::none()
        };
        stats.render(&note(&cursor, true, Scissored::default()));
        let scanout = PlaneUse {
            primary: Primary::Scanout,
            ..PlaneUse::none()
        };
        stats.render(&note(&scanout, true, Scissored::default()));

        assert_eq!(stats.renders, 4);
        assert_eq!(stats.frames_rendered, 3);
        assert_eq!(stats.empty_frames, 1);
        assert_eq!(stats.primary_frames, 1);
        assert_eq!(stats.plane_only_frames, 1);
        assert_eq!(stats.scanout_frames, 1);
        assert_eq!(stats.cursor_plane_frames, 1);
        assert_eq!(stats.damage_px_total, 75);
        assert_eq!(stats.damage_px_max, 75);
        assert_eq!(stats.last_rects.len(), 2);
        assert_eq!(
            stats.bounds,
            Some(DamageRect {
                x: 0,
                y: 0,
                width: 25,
                height: 5
            })
        );
        assert_eq!(stats.scissored_total.total.area, 75);
        assert_eq!(stats.wakeups.repaint, 4);
    }

    #[test]
    fn the_backdrop_and_blur_passes_are_listed_and_counted_in_the_total_once() {
        use crate::render::PassStats;
        let frame = RenderStats {
            solid: PassStats { draws: 2, area: 20 },
            backdrop: PassStats { draws: 1, area: 100 },
            ..RenderStats::default()
        };
        let chains = RenderStats {
            blur: PassStats { draws: 3, area: 70 },
            // The jobs' own scene draws are not the frame's and are left out.
            solid: PassStats { draws: 9, area: 999 },
            ..RenderStats::default()
        };
        let scissored = Scissored::from_render(&frame).with_chains(&chains);
        assert_eq!(scissored.backdrop, PassCounts { draws: 1, area: 100 });
        assert_eq!(scissored.blur, PassCounts { draws: 3, area: 70 });
        assert_eq!(scissored.solid, PassCounts { draws: 2, area: 20 });
        assert_eq!(scissored.total, PassCounts { draws: 6, area: 190 });
        let mut sum = Scissored::default();
        sum.add(&scissored);
        sum.add(&scissored);
        assert_eq!(sum.blur.area, 140);
    }

    #[test]
    fn a_reset_zeroes_the_counters_and_keeps_the_output_size() {
        let mut stats = DamageStats::default();
        let painted = PlaneUse::painted(vec![rect(0, 0, 10, 10)]);
        stats.render(&note(&painted, true, scissored(100)));
        stats.flipped();
        stats.reset();
        assert_eq!(stats.renders, 0);
        assert_eq!(stats.damage_px_total, 0);
        assert_eq!(stats.wakeups, Wakeups::default());
        assert_eq!(stats.output_px, 1000);
    }
}
