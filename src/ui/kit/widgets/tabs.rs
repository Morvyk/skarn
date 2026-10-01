//! Tabs (02 §12.2): a segmented control of equal parts (the mixer's Mixer and Devices), or a row
//! of pills sized to their labels (the media card's players).
//!
//! Every tab is a widget of its own ([`tab_id`]) with a hit and a focus stop, and the tabs are
//! one focus group, so Left and Right walk them. Choosing one is the owner's: a click or Enter on
//! a tab, or Ctrl+Tab anywhere in the surface ([`tab_cycle`]), which the owner maps.

// The mixer and the media card draw them (CMP.10, CMP.11).
#![allow(dead_code)]

use smithay::input::pointer::CursorIcon;

use super::{hover, radii, rings, Ctx, OFF, PART_BODY, PART_OWN};
use crate::ui::kit::{inset, measure::TextMeasure, rect, Align, Frame, Rect, TextStyle, WidgetId};

/// The height of a segmented control (03 §6.7.3).
pub const TAB_HEIGHT: i32 = 32;
/// The widest a fitted tab gets (the media card's players, 03 §6.8.5).
pub const FITTED_TAB_MAX: i32 = 110;
/// The room on either side of a fitted tab's label.
pub const TAB_PADDING: i32 = 10;
/// The gap between fitted tabs.
pub const FITTED_TAB_GAP: i32 = 4;
/// How far a segmented control's pills sit inside its track.
const TRACK_INSET: i32 = 2;

/// The widget of tab `index` of the tabs `group`.
pub fn tab_id(group: WidgetId, index: usize) -> WidgetId {
    // FNV-1a over the index's bytes, continuing from the group's hash, as `widget_id` would hash
    // the group's key followed by them.
    let mut hash = group;
    for byte in (index as u64).to_le_bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// The tab Ctrl+Tab (`forward`) or Ctrl+Shift+Tab chooses after `current` of `count`, wrapping.
pub fn tab_cycle(current: usize, count: usize, forward: bool) -> usize {
    if count == 0 {
        return 0;
    }
    let current = current.min(count - 1);
    if forward {
        (current + 1) % count
    } else {
        (current + count - 1) % count
    }
}

/// A segmented control in `r` (32 px tall, 03 §6.7.3): one equal part per label, the current one
/// `card_active`, on a track in the card colour. Returns the tabs' rectangles.
pub fn tabs(frame: &mut Frame, ctx: &Ctx<'_>, id: WidgetId, r: Rect, labels: &[&str], current: usize) -> Vec<Rect> {
    let n = labels.len() as i32;
    if n == 0 {
        return Vec::new();
    }
    let radius = ctx.theme.control_radius as f32;
    frame.fill((id, PART_BODY), r, ctx.theme.tile, radii(radius));
    let inner = inset(r, TRACK_INSET);
    // Every part's edges on `inner.w * i / n`, so the parts share the width without a pixel lost.
    let rects: Vec<Rect> = (0..n)
        .map(|i| {
            let x0 = inner.size.w * i / n;
            let x1 = inner.size.w * (i + 1) / n;
            rect(inner.loc.x + x0, inner.loc.y, x1 - x0, inner.size.h)
        })
        .collect();
    let pill = (radius - TRACK_INSET as f32).max(2.0);
    draw(frame, ctx, id, &rects, labels, current, pill);
    rects
}

/// The widths of fitted tabs whose labels want `wanted` pixels (padding included) in `available`
/// pixels with `gap` between them: each as wide as it wants up to `max`, and when they do not fit,
/// the widest cut to a common width so that they do (the narrow ones keep theirs), their labels
/// ellipsised. The sum with the gaps never exceeds `available`.
pub fn fit_tabs(wanted: &[i32], available: i32, gap: i32, max: i32) -> Vec<i32> {
    let n = wanted.len() as i32;
    if n == 0 {
        return Vec::new();
    }
    let widths: Vec<i32> = wanted.iter().map(|w| (*w).clamp(0, max.max(0))).collect();
    let room = (available - gap * (n - 1)).max(0);
    if widths.iter().sum::<i32>() <= room {
        return widths;
    }
    // The largest cap whose capped widths fit: the narrow tabs keep their width, the others
    // share what they leave equally.
    let mut sorted = widths.clone();
    sorted.sort_unstable();
    let mut left = room;
    let mut cap = 0;
    for (i, w) in sorted.iter().enumerate() {
        let rest = n - i as i32;
        let share = left / rest;
        if *w > share {
            cap = share;
            break;
        }
        left -= w;
        cap = *w;
    }
    widths.iter().map(|w| (*w).min(cap)).collect()
}

/// Tabs sized to their labels in `r` from its left edge (the media card's players, 03 §6.8.5):
/// each up to `max` wide ([`FITTED_TAB_MAX`]), shortened together when they do not fit
/// ([`fit_tabs`]), the current one `card_active`. Returns the tabs' rectangles.
#[allow(clippy::too_many_arguments)]
pub fn tabs_fitted(
    frame: &mut Frame,
    ctx: &Ctx<'_>,
    measure: &mut TextMeasure<'_>,
    id: WidgetId,
    r: Rect,
    labels: &[&str],
    current: usize,
    max: i32,
) -> Vec<Rect> {
    let font = ctx.theme.font(TextStyle::Body);
    let wanted: Vec<i32> = labels
        .iter()
        .map(|label| measure.width(label, font) + 2 * TAB_PADDING)
        .collect();
    let widths = fit_tabs(&wanted, r.size.w, FITTED_TAB_GAP, max);
    let mut x = r.loc.x;
    let rects: Vec<Rect> = widths
        .iter()
        .map(|w| {
            let tab = rect(x, r.loc.y, *w, r.size.h);
            x += w + FITTED_TAB_GAP;
            tab
        })
        .collect();
    draw(frame, ctx, id, &rects, labels, current, ctx.theme.control_radius as f32);
    rects
}

/// The tabs at `rects`, one per label: a pill in `card_active` behind the current one, the hover
/// highlight, the label (dimmed but for the current one), each a hit and a stop of group `id`.
fn draw(frame: &mut Frame, ctx: &Ctx<'_>, id: WidgetId, rects: &[Rect], labels: &[&str], current: usize, radius: f32) {
    let theme = ctx.theme;
    frame.grouped(id, |frame| {
        for (index, (r, label)) in rects.iter().zip(labels).enumerate() {
            let tab = tab_id(id, index);
            let chosen = index == current;
            rings(frame, ctx, tab, *r, radius, None, true);
            let pill = if chosen { theme.active } else { OFF };
            frame.fill((tab, PART_BODY), *r, pill, radii(radius));
            hover(frame, ctx, tab, *r, radii(radius), true);
            let color = if chosen { theme.text } else { theme.text_dim };
            let label_rect = rect(
                r.loc.x + TAB_PADDING / 2,
                r.loc.y,
                (r.size.w - TAB_PADDING).max(0),
                r.size.h,
            );
            frame.text(
                (tab, PART_OWN),
                label_rect,
                label,
                theme.font(TextStyle::Body),
                color,
                Align::Centre,
            );
            frame.hit(tab, *r, CursorIcon::Pointer);
            frame.stop(tab, *r);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        decor::Rgba,
        panel::theme::PanelTheme,
        ui::kit::{measure::MeasureCache, nav, Prim, WidgetState},
    };

    #[test]
    fn fitted_tabs_keep_their_width_when_they_fit() {
        assert_eq!(fit_tabs(&[60, 80, 100], 400, 4, 110), vec![60, 80, 100]);
        // Each at most `max`.
        assert_eq!(fit_tabs(&[60, 300], 400, 4, 110), vec![60, 110]);
        assert!(fit_tabs(&[], 400, 4, 110).is_empty());
    }

    #[test]
    fn fitted_tabs_share_what_is_left_when_they_do_not_fit() {
        // 60 + 2 × 110 + 8 = 288 > 250: the narrow one keeps 60, the others share 250 − 8 − 60.
        assert_eq!(fit_tabs(&[60, 110, 110], 250, 4, 110), vec![60, 91, 91]);
        let widths = fit_tabs(&[60, 200, 200], 250, 4, 110);
        assert_eq!(widths, vec![60, 91, 91]);
        assert!(widths.iter().sum::<i32>() + 8 <= 250);
        // All wide: equal shares.
        assert_eq!(fit_tabs(&[110, 110, 110, 110], 200, 4, 110), vec![47, 47, 47, 47]);
        // Never more than there is, whatever the mix.
        for available in [0, 1, 7, 50, 99, 150, 333, 1000] {
            let wanted = [5, 140, 33, 110, 72, 90];
            let widths = fit_tabs(&wanted, available, 4, 110);
            let used: i32 = widths.iter().sum::<i32>() + 4 * 5;
            assert!(used <= available.max(20), "{available}: {widths:?}");
            assert!(widths
                .iter()
                .zip(wanted)
                .all(|(w, want)| *w <= want.min(110) && *w >= 0));
        }
        // No room even for the gaps: nothing.
        assert_eq!(fit_tabs(&[50, 50], 3, 4, 110), vec![0, 0]);
    }

    #[test]
    fn segmented_tabs_share_the_width_and_show_the_current_one() {
        let theme = PanelTheme::default().kit();
        let state = WidgetState::default();
        let ctx = Ctx {
            theme: &theme,
            state: &state,
        };
        let id = 42;
        let r = rect(10, 10, 381, TAB_HEIGHT);
        let mut frame = Frame::new((400, 100).into());
        let rects = tabs(&mut frame, &ctx, id, r, &["Mixer", "Devices"], 1);
        // Equal halves of the inset track, meeting without a gap or an overlap.
        assert_eq!(rects, vec![rect(12, 12, 188, 28), rect(200, 12, 189, 28)]);
        let pill = |index: usize| {
            frame.prims.iter().find_map(|prim| match prim {
                Prim::Fill { key, color, .. } if *key == (tab_id(id, index), PART_BODY) => Some(*color),
                _ => None,
            })
        };
        assert_eq!(pill(0), Some(Rgba::rgba(0, 0, 0, 0)));
        assert_eq!(pill(1), Some(theme.active));
        // One group of two stops, walked by Left and Right.
        assert_eq!(frame.stops.len(), 2);
        assert!(frame.stops.iter().all(|stop| stop.group == Some(id)));
        let mut walk = WidgetState {
            focused: Some(tab_id(id, 0)),
            ..Default::default()
        };
        nav::navigate(&frame, &mut walk, nav::NavKey::Arrow(nav::Direction::Right));
        assert_eq!(walk.focused, Some(tab_id(id, 1)));
        assert_ne!(tab_id(id, 0), tab_id(id, 1));
        assert_ne!(tab_id(id, 0), tab_id(43, 0));
        assert_eq!(
            frame.hit_at((300.0, 20.0).into()).map(|hit| hit.id),
            Some(tab_id(id, 1))
        );
    }

    #[test]
    fn fitted_tabs_measure_their_labels() {
        let theme = PanelTheme::default().kit();
        let state = WidgetState::default();
        let ctx = Ctx {
            theme: &theme,
            state: &state,
        };
        let mut cache = MeasureCache::new();
        let mut measure = TextMeasure::estimating(&mut cache);
        let mut frame = Frame::new((400, 100).into());
        let labels = ["▶ Firefox", "Spotify — a very long player name indeed"];
        let rects = tabs_fitted(
            &mut frame,
            &ctx,
            &mut measure,
            1,
            rect(0, 0, 360, 28),
            &labels,
            0,
            FITTED_TAB_MAX,
        );
        let short = measure.width(labels[0], theme.font(TextStyle::Body)) + 2 * TAB_PADDING;
        assert_eq!(rects[0], rect(0, 0, short, 28));
        assert_eq!(rects[1], rect(short + FITTED_TAB_GAP, 0, FITTED_TAB_MAX, 28));
    }

    #[test]
    fn ctrl_tab_cycles() {
        assert_eq!(tab_cycle(0, 2, true), 1);
        assert_eq!(tab_cycle(1, 2, true), 0);
        assert_eq!(tab_cycle(0, 3, false), 2);
        assert_eq!(tab_cycle(9, 3, true), 0, "a stale index starts from the last");
        assert_eq!(tab_cycle(0, 0, true), 0);
    }
}
