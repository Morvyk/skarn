//! Edge snapping: a window dragged to the top of an output is maximized there, to its left or
//! right side it takes that half, and to a corner that quarter. While the drag is at such an
//! edge a ghost shows where the window will go: a translucent card in the accent colour that
//! grows from the window's frame to the zone and fades in, drawn just beneath the window being
//! dragged. Letting go there snaps it; dragging a snapped window away gives it back the size it
//! had before (as a maximized window's drag already did).
//!
//! **Edges between outputs.** An edge another output continues across is a way to that output,
//! not a wall: the pointer crosses it while windows move between monitors. Such an edge (where
//! the pointer is: a shorter neighbour leaves the rest of the edge outer) only snaps once the
//! pointer has rested within [`ENTER_BAND`] of it for `[snap] shared_edge_delay_ms`; an outer edge,
//! where the pointer stops by itself, snaps at once. A zone, once shown, stays while the pointer
//! is within [`LEAVE_BAND`] of its edge, so the ghost does not flicker on a hand that trembles.
//!
//! **Zones.** At the top edge: maximize, but within `corner_size` of a side the top quarter of
//! that side. At a side: that half, but within `corner_size` of the top or the bottom that
//! quarter. At the bottom edge: nothing, but within `corner_size` of a side that bottom quarter.
//! Every zone is a part of the output's work area (the part the bar and other panels leave).
//!
//! [`zone_at`] and [`SnapZone::rect`] are pure; [`SnapState`] holds the drag's zone, the pending
//! wait of a shared edge and the ghost, which [`ghost_elements`] draws. Applying a zone to a
//! window is the shell's ([`crate::shell`]: `snap_window`, `unsnap_window`).

use std::{str::FromStr, time::Duration};

use serde::{Deserialize, Serialize};
use smithay::{
    backend::renderer::{
        element::{solid::SolidColorRenderElement, Id, Kind},
        utils::CommitCounter,
        Color32F,
    },
    desktop::Window,
    utils::{Logical, Physical, Point, Rectangle, Scale},
};

use crate::{
    backend::render_elements::{ColorManaged, ShadowElement, SkarnRenderElement},
    color::{ImageDescription, OutputColorState},
    decor::Rgba,
    render::{CornerClip, ShadowParams},
};

/// How close to an edge (logical pixels) the pointer has to come for its zone.
pub const ENTER_BAND: f64 = 6.0;
/// How far from its edge the pointer may go before a shown zone goes.
pub const LEAVE_BAND: f64 = 32.0;
/// How long the ghost takes to grow into its zone, or to fade.
pub const GHOST_DURATION: Duration = Duration::from_millis(160);
/// The ghost's fill and outline: the accent at these alphas.
const GHOST_FILL_ALPHA: f32 = 0.22;
const GHOST_OUTLINE_ALPHA: f32 = 0.75;
/// The outline's width, logical pixels.
const GHOST_OUTLINE: i32 = 2;
/// How far inside the zone the ghost is drawn, logical pixels: a gap shows it is not a window.
const GHOST_INSET: i32 = 6;

/// Where a snapped window goes on its output's work area.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SnapZone {
    Maximize,
    Left,
    Right,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

impl SnapZone {
    pub const ALL: [SnapZone; 7] = [
        SnapZone::Maximize,
        SnapZone::Left,
        SnapZone::Right,
        SnapZone::TopLeft,
        SnapZone::TopRight,
        SnapZone::BottomLeft,
        SnapZone::BottomRight,
    ];

    /// The IPC's and the log's spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            SnapZone::Maximize => "maximize",
            SnapZone::Left => "left",
            SnapZone::Right => "right",
            SnapZone::TopLeft => "top-left",
            SnapZone::TopRight => "top-right",
            SnapZone::BottomLeft => "bottom-left",
            SnapZone::BottomRight => "bottom-right",
        }
    }

    /// The part of `area` (an output's work area) the zone is: halves and quarters split it at its
    /// middle, the left and top parts taking the odd pixel's floor.
    pub fn rect(self, area: Rectangle<i32, Logical>) -> Rectangle<i32, Logical> {
        let (x, y, w, h) = (area.loc.x, area.loc.y, area.size.w, area.size.h);
        let (left_w, top_h) = (w / 2, h / 2);
        let (right_w, bottom_h) = (w - left_w, h - top_h);
        let rect = |x, y, w, h| Rectangle::new((x, y).into(), (w, h).into());
        match self {
            SnapZone::Maximize => area,
            SnapZone::Left => rect(x, y, left_w, h),
            SnapZone::Right => rect(x + left_w, y, right_w, h),
            SnapZone::TopLeft => rect(x, y, left_w, top_h),
            SnapZone::TopRight => rect(x + left_w, y, right_w, top_h),
            SnapZone::BottomLeft => rect(x, y + top_h, left_w, bottom_h),
            SnapZone::BottomRight => rect(x + left_w, y + top_h, right_w, bottom_h),
        }
    }

    /// The edges of its output the zone touches (left, right, top, bottom): what a snapped
    /// window is told it is tiled against (`xdg_toplevel`'s `tiled_*` states).
    pub fn tiled(self) -> [bool; 4] {
        match self {
            SnapZone::Maximize => [true; 4],
            SnapZone::Left => [true, false, true, true],
            SnapZone::Right => [false, true, true, true],
            SnapZone::TopLeft => [true, false, true, false],
            SnapZone::TopRight => [false, true, true, false],
            SnapZone::BottomLeft => [true, false, false, true],
            SnapZone::BottomRight => [false, true, false, true],
        }
    }

    /// The zone on the other side, left for right (`Super+Left` on a right half restores it).
    pub fn mirrored(self) -> SnapZone {
        match self {
            SnapZone::Maximize => SnapZone::Maximize,
            SnapZone::Left => SnapZone::Right,
            SnapZone::Right => SnapZone::Left,
            SnapZone::TopLeft => SnapZone::TopRight,
            SnapZone::TopRight => SnapZone::TopLeft,
            SnapZone::BottomLeft => SnapZone::BottomRight,
            SnapZone::BottomRight => SnapZone::BottomLeft,
        }
    }

    /// Whether the zone is on the left half of its output.
    pub fn is_left(self) -> bool {
        matches!(self, SnapZone::Left | SnapZone::TopLeft | SnapZone::BottomLeft)
    }

    /// Whether the zone is on the right half of its output.
    pub fn is_right(self) -> bool {
        matches!(self, SnapZone::Right | SnapZone::TopRight | SnapZone::BottomRight)
    }
}

impl FromStr for SnapZone {
    type Err = String;

    fn from_str(s: &str) -> Result<SnapZone, String> {
        SnapZone::ALL
            .into_iter()
            .find(|zone| zone.as_str() == s)
            .ok_or_else(|| format!("unknown snap zone {s:?}"))
    }
}

/// The sides of an output: top, right, bottom, left.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sides {
    pub top: bool,
    pub right: bool,
    pub bottom: bool,
    pub left: bool,
}

/// Which sides of `output` another of `others` continues at the pointer's `p`: the output on
/// the other side of that edge, level with the pointer.
pub fn shared_sides(output: Rectangle<i32, Logical>, others: &[Rectangle<i32, Logical>], p: Point<f64, Logical>) -> Sides {
    let (x0, y0) = (output.loc.x, output.loc.y);
    let (x1, y1) = (x0 + output.size.w, y0 + output.size.h);
    let spans_y = |other: &Rectangle<i32, Logical>| f64::from(other.loc.y) <= p.y && p.y < f64::from(other.loc.y + other.size.h);
    let spans_x = |other: &Rectangle<i32, Logical>| f64::from(other.loc.x) <= p.x && p.x < f64::from(other.loc.x + other.size.w);
    let mut sides = Sides::default();
    for other in others.iter().filter(|other| **other != output) {
        sides.left |= other.loc.x + other.size.w == x0 && spans_y(other);
        sides.right |= other.loc.x == x1 && spans_y(other);
        sides.top |= other.loc.y + other.size.h == y0 && spans_x(other);
        sides.bottom |= other.loc.y == y1 && spans_x(other);
    }
    sides
}

/// The zone the pointer at `p` is in on `output` (logical), within `band` of an edge, with
/// corners `corner` long along each edge, and the edges that put it there.
pub fn zone_at(
    p: Point<f64, Logical>,
    output: Rectangle<i32, Logical>,
    band: f64,
    corner: f64,
) -> Option<(SnapZone, Sides)> {
    let rect = output.to_f64();
    let (x0, y0) = (rect.loc.x, rect.loc.y);
    let (x1, y1) = (x0 + rect.size.w, y0 + rect.size.h);
    if p.x < x0 - band || p.x >= x1 + band || p.y < y0 - band || p.y >= y1 + band {
        return None;
    }
    let near = Sides {
        top: p.y < y0 + band,
        right: p.x >= x1 - band,
        bottom: p.y >= y1 - band,
        left: p.x < x0 + band,
    };
    let (by_left, by_right) = (p.x < x0 + corner, p.x >= x1 - corner);
    let (by_top, by_bottom) = (p.y < y0 + corner, p.y >= y1 - corner);
    let zone = if near.top && (near.left || by_left) {
        SnapZone::TopLeft
    } else if near.top && (near.right || by_right) {
        SnapZone::TopRight
    } else if near.bottom && (near.left || by_left) {
        SnapZone::BottomLeft
    } else if near.bottom && (near.right || by_right) {
        SnapZone::BottomRight
    } else if near.top {
        SnapZone::Maximize
    } else if near.left {
        if by_top {
            SnapZone::TopLeft
        } else if by_bottom {
            SnapZone::BottomLeft
        } else {
            SnapZone::Left
        }
    } else if near.right {
        if by_top {
            SnapZone::TopRight
        } else if by_bottom {
            SnapZone::BottomRight
        } else {
            SnapZone::Right
        }
    } else {
        return None;
    };
    Some((zone, near))
}

/// Whether every edge in `near` is one another output continues (`shared`): the pointer could
/// be passing through to it, so the zone waits.
pub fn only_shared(near: Sides, shared: Sides) -> bool {
    let pairs = [
        (near.top, shared.top),
        (near.right, shared.right),
        (near.bottom, shared.bottom),
        (near.left, shared.left),
    ];
    pairs.iter().any(|(near, _)| *near) && pairs.iter().all(|(near, shared)| !near || *shared)
}

// ---- the config ---------------------------------------------------------------------------------

/// `[snap]`: edge snapping while a window is dragged.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct SnapConfig {
    /// Snap a dragged window at the edges of its output.
    pub enabled: bool,
    /// How long the pointer rests at an edge another output continues across before its zone
    /// shows, 0 ..= 5000 ms (0: at once, as an outer edge).
    #[serde(deserialize_with = "checked::delay")]
    pub shared_edge_delay_ms: u32,
    /// How far along an edge from an output's corner its corner zone reaches, 0 ..= 1000 logical
    /// pixels (0: no quarters by dragging).
    #[serde(deserialize_with = "checked::corner")]
    pub corner_size: u32,
}

impl Default for SnapConfig {
    fn default() -> Self {
        SnapConfig {
            enabled: true,
            shared_edge_delay_ms: 400,
            corner_size: 64,
        }
    }
}

impl SnapConfig {
    /// For `--check-config`.
    pub fn describe(&self) -> String {
        format!(
            "enabled={} shared_edge_delay_ms={} corner_size={}",
            self.enabled, self.shared_edge_delay_ms, self.corner_size
        )
    }
}

mod checked {
    use serde::{de::Error, Deserialize, Deserializer};

    pub fn delay<'de, D: Deserializer<'de>>(de: D) -> Result<u32, D::Error> {
        let value = u32::deserialize(de)?;
        if value > 5000 {
            return Err(D::Error::custom(format!("shared_edge_delay_ms {value} is outside 0 ..= 5000")));
        }
        Ok(value)
    }

    pub fn corner<'de, D: Deserializer<'de>>(de: D) -> Result<u32, D::Error> {
        let value = u32::deserialize(de)?;
        if value > 1000 {
            return Err(D::Error::custom(format!("corner_size {value} is outside 0 ..= 1000")));
        }
        Ok(value)
    }
}

// ---- the drag's state and the ghost -------------------------------------------------------------

/// A zone shown for the dragged window: where letting go puts it.
#[derive(Clone, Debug, PartialEq)]
pub struct Active {
    pub zone: SnapZone,
    pub output: String,
    /// The frame the window gets (global, logical).
    pub rect: Rectangle<i32, Logical>,
}

/// The ghost: the card that grows from the window's frame into its zone, or fades away.
#[derive(Clone, Debug)]
pub struct Ghost {
    pub window: Window,
    pub output: String,
    pub from: Rectangle<f64, Logical>,
    pub to: Rectangle<f64, Logical>,
    pub start: Duration,
    /// It is fading out (the zone went), shrinking back towards `from`.
    pub leaving: bool,
}

/// How far a ghost `elapsed` into its animation is from where it started (0 ..= 1) and how
/// opaque it is: it eases out into its zone and fades in, or fades out moving back a little.
pub fn ghost_curve(elapsed: Duration, leaving: bool) -> (f64, f64) {
    let t = (elapsed.as_secs_f64() / GHOST_DURATION.as_secs_f64()).clamp(0.0, 1.0);
    let eased = 1.0 - (1.0 - t).powi(3);
    if leaving {
        (eased * 0.3, 1.0 - eased)
    } else {
        (eased, eased)
    }
}

impl Ghost {
    /// Its rectangle (global, logical) and opacity at `now`.
    pub fn at(&self, now: Duration) -> (Rectangle<f64, Logical>, f32) {
        let (k, alpha) = ghost_curve(now.saturating_sub(self.start), self.leaving);
        let (from, to) = if self.leaving { (self.to, self.from) } else { (self.from, self.to) };
        let lerp = |a: f64, b: f64| a + (b - a) * k;
        let rect = Rectangle::new(
            (lerp(from.loc.x, to.loc.x), lerp(from.loc.y, to.loc.y)).into(),
            (lerp(from.size.w, to.size.w), lerp(from.size.h, to.size.h)).into(),
        );
        (rect, alpha as f32)
    }

    /// Whether it still changes after `now`.
    pub fn animating(&self, now: Duration) -> bool {
        now.saturating_sub(self.start) < GHOST_DURATION
    }

    /// Whether it is gone by `now` (faded out).
    pub fn gone(&self, now: Duration) -> bool {
        self.leaving && !self.animating(now)
    }
}

/// The drag's snapping: the zone shown, the shared edge waited on, the ghost.
pub struct SnapState {
    pub active: Option<Active>,
    /// A zone on a shared edge the pointer rests at, and the timer that shows it.
    pub pending: Option<(Active, smithay::reexports::calloop::RegistrationToken)>,
    pub ghost: Option<Ghost>,
    /// The ghost's elements' identities (fill, outline) and the
    /// commit that moves when it changes.
    ids: [Id; 2],
    commit: CommitCounter,
    last: Option<(Rectangle<i32, Physical>, u32)>,
}

impl Default for SnapState {
    fn default() -> Self {
        SnapState {
            active: None,
            pending: None,
            ghost: None,
            ids: std::array::from_fn(|_| Id::new()),
            commit: CommitCounter::default(),
            last: None,
        }
    }
}

impl std::fmt::Debug for SnapState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SnapState")
            .field("active", &self.active)
            .field("pending", &self.pending.as_ref().map(|(active, _)| active))
            .field("ghost", &self.ghost.is_some())
            .finish()
    }
}

impl SnapState {
    /// Whether the ghost on `output` still moves after `now` (the output draws at its refresh).
    pub fn animating_on(&self, output: &str, now: Duration) -> bool {
        self.ghost
            .as_ref()
            .is_some_and(|ghost| ghost.output == output && ghost.animating(now))
    }

    /// The ghost's elements on `output` (at `origin`, global logical, and `scale`), front to back,
    /// and the window they go beneath; nothing when it shows nowhere there.
    #[allow(clippy::too_many_arguments)]
    pub fn ghost_elements(
        &mut self,
        output: &str,
        origin: Point<i32, Logical>,
        scale: Scale<f64>,
        now: Duration,
        accent: Rgba,
        radius: f32,
        output_color: &OutputColorState,
    ) -> Option<(Window, Vec<SkarnRenderElement>)> {
        let ghost = self.ghost.as_ref().filter(|ghost| ghost.output == output && !ghost.gone(now))?;
        let window = ghost.window.clone();
        let (rect, alpha) = ghost.at(now);
        if alpha <= 0.0 {
            return None;
        }
        let inset = f64::from(GHOST_INSET);
        let logical = Rectangle::<f64, Logical>::new(
            (rect.loc.x - f64::from(origin.x) + inset, rect.loc.y - f64::from(origin.y) + inset).into(),
            ((rect.size.w - 2.0 * inset).max(1.0), (rect.size.h - 2.0 * inset).max(1.0)).into(),
        );
        let physical = logical.to_physical_precise_round(scale);
        if physical.size.w <= 0 || physical.size.h <= 0 {
            return None;
        }
        let key = (physical, (alpha * 1000.0) as u32);
        if self.last != Some(key) {
            self.last = Some(key);
            self.commit.increment();
        }
        let sf = scale.x as f32;
        let outer_radius = (radius + 4.0) * sf;
        let outline = (f64::from(GHOST_OUTLINE) * scale.x).round().max(1.0) as i32;
        let colour = |a: f32| {
            let c = accent.to_color32f();
            let k = a * alpha / c.a().max(f32::EPSILON);
            Color32F::new(c.r() * k, c.g() * k, c.b() * k, c.a() * k)
        };
        let (w, h) = (physical.size.w, physical.size.h);
        let inner = Rectangle::<i32, Physical>::new(
            (physical.loc.x + outline, physical.loc.y + outline).into(),
            ((w - 2 * outline).max(1), (h - 2 * outline).max(1)).into(),
        );
        let inner_radius = (outer_radius - outline as f32).max(0.0);
        let commit = self.commit;
        // The outline: a rounded box with its inside cut out, both edges round and antialiased
        // (the shadow shader at its sharpest, with a hole).
        let ring = ShadowParams {
            rect: Rectangle::from_size(physical.size),
            radii: [outer_radius; 4],
            sigma: 0.0,
            color: colour(GHOST_OUTLINE_ALPHA),
            hole: Some((Rectangle::new((outline, outline).into(), inner.size), inner_radius)),
        };
        // The fill: inside the outline, rounded as its inner edge.
        let fill = SkarnRenderElement::Solid(
            ColorManaged::new(
                SolidColorRenderElement::new(
                    self.ids[0].clone(),
                    inner,
                    commit,
                    colour(GHOST_FILL_ALPHA),
                    Kind::Unspecified,
                ),
                ImageDescription::SDR_SRGB,
                output_color,
            )
            .with_corner(Some(CornerClip::uniform(inner, inner_radius))),
        );
        let ring = SkarnRenderElement::Shadow(ColorManaged::new(
            ShadowElement::new(self.ids[1].clone(), commit, physical, ring),
            ImageDescription::SDR_SRGB,
            output_color,
        ));
        let elements = vec![ring, fill];
        Some((window, elements))
    }
}

/// Puts the ghost's `ghost` elements into an output's list (front to back) just beneath the
/// elements of `window`, or above every window when `window` has none there; the marks of the
/// groups after it and the xray backdrop's start move along. `false` when the list has no
/// windows to place it among.
pub fn insert_ghost(
    elements: &mut Vec<SkarnRenderElement>,
    marks: &mut [crate::backend::padding::Mark],
    xray_start: &mut Option<usize>,
    window: &Window,
    ghost: Vec<SkarnRenderElement>,
) -> bool {
    use crate::backend::padding::Slot;
    let own = marks.iter().position(|mark| mark.slot == Slot::Window(window.clone()));
    let at = match own {
        Some(own) => marks[own].range.end,
        None => match marks
            .iter()
            .filter(|mark| matches!(mark.slot, Slot::Window(_)))
            .map(|mark| mark.range.start)
            .min()
        {
            Some(start) => start,
            None => return false,
        },
    };
    let n = ghost.len();
    elements.splice(at..at, ghost);
    for (index, mark) in marks.iter_mut().enumerate() {
        if Some(index) == own {
            // Beneath the window's own elements, in its group.
            mark.range.end += n;
        } else if mark.range.start >= at {
            mark.range.start += n;
            mark.range.end += n;
        }
    }
    if let Some(start) = xray_start.as_mut().filter(|start| **start >= at) {
        *start += n;
    }
    true
}

// ---- the drag -------------------------------------------------------------------------------

impl crate::state::Skarn {
    /// The time the ghost animates by.
    fn snap_now(&self) -> Duration {
        self.clock.now().into()
    }

    /// The frame `window` shows now (global, logical), where a ghost starts from.
    fn snap_frame_of(&self, window: &Window) -> Option<Rectangle<f64, Logical>> {
        let rect = crate::backend::render_elements::decoration_frame(&self.decorations, &self.space, window)
            .map(|(rect, _)| rect)
            .or_else(|| self.space.element_geometry(window))?;
        Some(rect.to_f64())
    }

    /// The pointer of a drag of `window` moved to `p` (global, logical): the zone it is in shows,
    /// or waits at an edge another output continues, or goes (see the module documentation).
    pub(crate) fn snap_drag_moved(&mut self, window: &Window, p: Point<f64, Logical>) {
        if !self.config.snap.enabled
            || crate::window::is_fullscreen(window)
            || crate::window::is_override_redirect(window)
        {
            return;
        }
        let outputs: Vec<(smithay::output::Output, Rectangle<i32, Logical>)> = self
            .space
            .outputs()
            .filter_map(|output| Some((output.clone(), self.space.output_geometry(output)?)))
            .collect();
        let Some((output, geometry)) = outputs
            .iter()
            .find(|(_, geometry)| geometry.to_f64().contains(p))
            .cloned()
        else {
            self.snap_leave();
            return;
        };
        let name = output.name();
        let corner = f64::from(self.config.snap.corner_size);
        // A zone shown stays while the pointer is near its edge.
        if let Some(active) = &self.snap.active {
            if active.output == name && zone_at(p, geometry, LEAVE_BAND, corner).map(|(zone, _)| zone) == Some(active.zone) {
                return;
            }
        }
        let Some((zone, near)) = zone_at(p, geometry, ENTER_BAND, corner) else {
            self.snap_leave();
            return;
        };
        let Some(area) = self.work_area(&output) else {
            return;
        };
        let target = Active {
            zone,
            output: name,
            rect: zone.rect(area),
        };
        let rects: Vec<Rectangle<i32, Logical>> = outputs.iter().map(|(_, geometry)| *geometry).collect();
        let delay = self.config.snap.shared_edge_delay_ms;
        if delay > 0 && only_shared(near, shared_sides(geometry, &rects, p)) {
            if self.snap.pending.as_ref().is_some_and(|(pending, _)| *pending == target) {
                return;
            }
            self.snap_leave();
            let window = window.clone();
            let timer = smithay::reexports::calloop::timer::Timer::from_duration(Duration::from_millis(u64::from(delay)));
            let inserted = self.handle.insert_source(timer, move |_, _, state| {
                let still_dragging =
                    matches!(&state.interactive, Some(crate::shell::Interactive::Move(moving)) if *moving == window);
                if let Some((active, _)) = state.snap.pending.take() {
                    if still_dragging {
                        state.snap_show(&window, active);
                    }
                }
                smithay::reexports::calloop::timer::TimeoutAction::Drop
            });
            match inserted {
                Ok(token) => self.snap.pending = Some((target, token)),
                Err(err) => tracing::warn!("cannot wait at the shared edge: {}", err.error),
            }
            return;
        }
        self.snap_cancel_pending();
        self.snap_show(window, target);
    }

    /// Shows `target` for the drag of `window`: its ghost grows from where the ghost or the
    /// window is now.
    fn snap_show(&mut self, window: &Window, target: Active) {
        if self.snap.active.as_ref() == Some(&target) {
            return;
        }
        let now = self.snap_now();
        let from = match &self.snap.ghost {
            Some(ghost) if ghost.output == target.output && !ghost.leaving => ghost.at(now).0,
            _ => self.snap_frame_of(window).unwrap_or_else(|| target.rect.to_f64()),
        };
        self.snap.ghost = Some(Ghost {
            window: window.clone(),
            output: target.output.clone(),
            from,
            to: target.rect.to_f64(),
            start: now,
            leaving: false,
        });
        tracing::debug!(zone = target.zone.as_str(), output = target.output, "snap zone shown");
        self.snap.active = Some(target);
        self.schedule_repaint_all();
    }

    /// The pointer left the zone: the ghost fades.
    fn snap_leave(&mut self) {
        self.snap_cancel_pending();
        if self.snap.active.take().is_none() {
            return;
        }
        self.snap_fade();
    }

    /// The ghost fades out from where it is.
    fn snap_fade(&mut self) {
        let now = self.snap_now();
        if let Some(ghost) = self.snap.ghost.as_mut().filter(|ghost| !ghost.leaving) {
            let (rect, _) = ghost.at(now);
            ghost.to = rect;
            ghost.from = rect;
            ghost.start = now;
            ghost.leaving = true;
            self.schedule_repaint_all();
        }
    }

    fn snap_cancel_pending(&mut self) {
        if let Some((_, token)) = self.snap.pending.take() {
            self.handle.remove(token);
        }
    }

    /// The drag of `window` ends with the button's release: snapped to the zone shown, if any.
    pub(crate) fn snap_drag_released(&mut self, window: &Window) {
        self.snap_cancel_pending();
        let Some(active) = self.snap.active.take() else {
            return;
        };
        let output = self.space.outputs().find(|output| output.name() == active.output).cloned();
        self.snap_fade();
        self.snap_window(window, active.zone, output);
    }

    /// The drag ended (released, or taken over): nothing waits, and the ghost fades.
    pub(crate) fn snap_drag_ended(&mut self) {
        self.snap_cancel_pending();
        self.snap.active = None;
        self.snap_fade();
    }
}

// ---- the keys ---------------------------------------------------------------------------------

/// Where `target` takes a window that is in `current` (`None`: neither snapped nor maximized):
/// a zone of its own output, the next output over and its zone there, back where it was, or
/// nothing to do. The output to the left or right is asked of `beside` when it matters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapMove {
    Zone(SnapZone),
    /// To this zone of the output on that side (`true`: the right).
    Beside(bool, SnapZone),
    Restore,
    Stay,
}

/// The move `target` makes from `current` (see [`SnapMove`]).
pub fn snap_move(current: Option<SnapZone>, target: skarn_ipc::action::SnapTarget) -> SnapMove {
    use skarn_ipc::action::SnapTarget as T;
    use SnapZone as Z;
    match target {
        T::Left => match current {
            Some(zone) if zone.is_right() => SnapMove::Restore,
            Some(zone) if zone.is_left() => SnapMove::Beside(false, zone.mirrored()),
            _ => SnapMove::Zone(Z::Left),
        },
        T::Right => match current {
            Some(zone) if zone.is_left() => SnapMove::Restore,
            Some(zone) if zone.is_right() => SnapMove::Beside(true, zone.mirrored()),
            _ => SnapMove::Zone(Z::Right),
        },
        T::Up => match current {
            None => SnapMove::Zone(Z::Maximize),
            Some(Z::Left) => SnapMove::Zone(Z::TopLeft),
            Some(Z::Right) => SnapMove::Zone(Z::TopRight),
            Some(Z::BottomLeft) => SnapMove::Zone(Z::Left),
            Some(Z::BottomRight) => SnapMove::Zone(Z::Right),
            Some(_) => SnapMove::Stay,
        },
        T::Down => match current {
            Some(Z::Maximize) => SnapMove::Restore,
            Some(Z::Left) => SnapMove::Zone(Z::BottomLeft),
            Some(Z::Right) => SnapMove::Zone(Z::BottomRight),
            Some(Z::TopLeft) => SnapMove::Zone(Z::Left),
            Some(Z::TopRight) => SnapMove::Zone(Z::Right),
            _ => SnapMove::Stay,
        },
        T::Maximize => SnapMove::Zone(Z::Maximize),
        T::TopLeft => SnapMove::Zone(Z::TopLeft),
        T::TopRight => SnapMove::Zone(Z::TopRight),
        T::BottomLeft => SnapMove::Zone(Z::BottomLeft),
        T::BottomRight => SnapMove::Zone(Z::BottomRight),
        T::Restore => SnapMove::Restore,
    }
}

impl crate::state::Skarn {
    /// `snap-window`: `window` snapped as `target` says ([`snap_move`]).
    pub(crate) fn snap_window_to(&mut self, window: &Window, target: skarn_ipc::action::SnapTarget) {
        if crate::window::is_fullscreen(window) || crate::window::is_override_redirect(window) {
            return;
        }
        // A maximize the client has not acknowledged yet counts: keys can come quicker.
        let current = if crate::window::is_maximized(window) || crate::window::is_maximized_pending(window) {
            Some(SnapZone::Maximize)
        } else {
            crate::shell::snapped_zone(window)
        };
        let output = self.snap_output_of(window);
        match snap_move(current, target) {
            SnapMove::Zone(zone) => self.snap_window(window, zone, output),
            SnapMove::Beside(right, zone) => {
                let beside = output.and_then(|output| self.snap_output_beside(&output, right));
                if let Some(beside) = beside {
                    self.snap_window(window, zone, Some(beside));
                }
            }
            SnapMove::Restore => self.unsnap_window(window),
            SnapMove::Stay => {}
        }
    }

    /// The output most of `window`'s frame is on.
    fn snap_output_of(&self, window: &Window) -> Option<smithay::output::Output> {
        let frame = self.snap_frame_of(window)?.to_i32_round();
        self.space
            .outputs()
            .filter_map(|output| {
                let overlap = self.space.output_geometry(output)?.intersection(frame)?;
                Some((output.clone(), i64::from(overlap.size.w) * i64::from(overlap.size.h)))
            })
            .max_by_key(|(_, area)| *area)
            .map(|(output, _)| output)
    }

    /// The output against `output`'s right side (`right`) or left side, overlapping it most.
    fn snap_output_beside(&self, output: &smithay::output::Output, right: bool) -> Option<smithay::output::Output> {
        let here = self.space.output_geometry(output)?;
        self.space
            .outputs()
            .filter(|other| *other != output)
            .filter_map(|other| {
                let there = self.space.output_geometry(other)?;
                let touches = if right {
                    there.loc.x == here.loc.x + here.size.w
                } else {
                    there.loc.x + there.size.w == here.loc.x
                };
                let overlap = (here.loc.y + here.size.h).min(there.loc.y + there.size.h) - here.loc.y.max(there.loc.y);
                (touches && overlap > 0).then(|| (other.clone(), overlap))
            })
            .max_by_key(|(_, overlap)| *overlap)
            .map(|(other, _)| other)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Logical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    const OUT: (i32, i32, i32, i32) = (0, 0, 1920, 1080);

    fn zone(x: f64, y: f64) -> Option<SnapZone> {
        zone_at((x, y).into(), rect(OUT.0, OUT.1, OUT.2, OUT.3), ENTER_BAND, 64.0).map(|(zone, _)| zone)
    }

    #[test]
    fn the_edges_and_corners_give_their_zones() {
        assert_eq!(zone(960.0, 0.0), Some(SnapZone::Maximize));
        assert_eq!(zone(0.0, 540.0), Some(SnapZone::Left));
        assert_eq!(zone(1919.0, 540.0), Some(SnapZone::Right));
        assert_eq!(zone(0.0, 0.0), Some(SnapZone::TopLeft));
        assert_eq!(zone(30.0, 0.0), Some(SnapZone::TopLeft), "along the top, near the left");
        assert_eq!(zone(0.0, 30.0), Some(SnapZone::TopLeft), "along the left, near the top");
        assert_eq!(zone(1919.0, 1079.0), Some(SnapZone::BottomRight));
        assert_eq!(zone(10.0, 1079.0), Some(SnapZone::BottomLeft));
        assert_eq!(zone(960.0, 1079.0), None, "the bottom's middle is nothing");
        assert_eq!(zone(960.0, 540.0), None);
        assert_eq!(zone(960.0, 20.0), None, "outside the band");
    }

    #[test]
    fn zones_split_the_work_area() {
        let area = rect(0, 0, 1921, 1035);
        assert_eq!(SnapZone::Maximize.rect(area), area);
        assert_eq!(SnapZone::Left.rect(area), rect(0, 0, 960, 1035));
        assert_eq!(SnapZone::Right.rect(area), rect(960, 0, 961, 1035));
        assert_eq!(SnapZone::TopRight.rect(area), rect(960, 0, 961, 517));
        assert_eq!(SnapZone::BottomLeft.rect(area), rect(0, 517, 960, 518));
        // On an output that is not at the origin.
        assert_eq!(SnapZone::Right.rect(rect(1920, 40, 2560, 1400)), rect(3200, 40, 1280, 1400));
    }

    #[test]
    fn an_edge_another_output_continues_is_shared_where_it_does() {
        let left = rect(0, 0, 1920, 1080);
        // A taller monitor on the right, starting 200 px lower.
        let right = rect(1920, 200, 2560, 1440);
        let outputs = [left, right];
        let at = |x: f64, y: f64| shared_sides(left, &outputs, (x, y).into());
        assert!(at(1919.0, 540.0).right);
        assert!(!at(1919.0, 100.0).right, "above the neighbour the edge is outer");
        assert!(!at(1919.0, 540.0).left);
        assert!(shared_sides(right, &outputs, (1920.0, 600.0).into()).left);
        // Only shared: waits. A corner with an outer edge in it does not.
        let near = |top, right| Sides {
            top,
            right,
            ..Sides::default()
        };
        assert!(only_shared(near(false, true), at(1919.0, 540.0)));
        assert!(!only_shared(near(true, true), at(1919.0, 540.0)), "the top is outer");
        assert!(!only_shared(Sides::default(), at(1919.0, 540.0)));
    }

    #[test]
    fn the_ghost_grows_into_its_zone_and_fades() {
        let ms = Duration::from_millis;
        assert_eq!(ghost_curve(ms(0), false), (0.0, 0.0));
        assert_eq!(ghost_curve(ms(160), false), (1.0, 1.0));
        assert_eq!(ghost_curve(ms(500), false), (1.0, 1.0), "it stays");
        let (k, alpha) = ghost_curve(ms(40), false);
        assert!(k > 0.5 && alpha > 0.5, "ease-out: most of the way early");
        assert_eq!(ghost_curve(ms(160), true).1, 0.0, "faded out");
        assert!(ghost_curve(ms(160), true).0 <= 0.3, "moving back only a little");
    }

    #[test]
    fn the_arrows_move_between_halves_quarters_and_outputs() {
        use skarn_ipc::action::SnapTarget as T;
        use SnapZone as Z;
        assert_eq!(snap_move(None, T::Left), SnapMove::Zone(Z::Left));
        assert_eq!(snap_move(Some(Z::Maximize), T::Left), SnapMove::Zone(Z::Left));
        assert_eq!(snap_move(Some(Z::Right), T::Left), SnapMove::Restore, "back from the other half");
        assert_eq!(snap_move(Some(Z::Left), T::Left), SnapMove::Beside(false, Z::Right), "on to the next output");
        assert_eq!(snap_move(Some(Z::TopLeft), T::Right), SnapMove::Restore);
        assert_eq!(snap_move(Some(Z::Right), T::Right), SnapMove::Beside(true, Z::Left));
        assert_eq!(snap_move(None, T::Up), SnapMove::Zone(Z::Maximize));
        assert_eq!(snap_move(Some(Z::Left), T::Up), SnapMove::Zone(Z::TopLeft));
        assert_eq!(snap_move(Some(Z::BottomRight), T::Up), SnapMove::Zone(Z::Right));
        assert_eq!(snap_move(Some(Z::Maximize), T::Up), SnapMove::Stay);
        assert_eq!(snap_move(Some(Z::Maximize), T::Down), SnapMove::Restore);
        assert_eq!(snap_move(Some(Z::Right), T::Down), SnapMove::Zone(Z::BottomRight));
        assert_eq!(snap_move(Some(Z::TopLeft), T::Down), SnapMove::Zone(Z::Left));
        assert_eq!(snap_move(None, T::Down), SnapMove::Stay);
        assert_eq!(snap_move(Some(Z::Left), T::Restore), SnapMove::Restore);
    }
}
