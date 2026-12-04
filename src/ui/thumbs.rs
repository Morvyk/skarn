//! Live thumbnails for the pictures of the dialogs' tiles.
//!
//! The screencast picker shows every source it offers as a live picture: a thumbnail the capture
//! subsystem draws ([`CaptureState::thumbnail_create`]), at most [`PICKER_FPS`] times a second
//! (the panel's hover previews ask for [`MAX_THUMBNAIL_FPS`]) and only when its source changed, in sRGB, without the pointer and never with Skarn's
//! overlays in it, so the picker does not show up in the picture of the output it is on. The
//! capture subsystem says when it drew some ([`Skarn::on_capture_thumbnails_updated`]), the
//! dialog's output is repainted, and the painter draws each picture with its damage: fitted
//! into its slot keeping its shape, cut to the scroll view and rounded ([`super::kit::paint`]).
//!
//! A thumbnail is not free: it is drawn again whenever its source changes, and one of an output
//! (or of all of them) keeps a mirror of the whole output, some 33 MB for a 4K one. A
//! [`ThumbSet`] therefore keeps thumbnails only for the tiles that show, or nearly:
//!
//! * A tile in view gets one, and so does a tile less than its own height above or below the
//!   scroll view ([`in_view`]): scrolling by a row finds the pictures there drawn already.
//! * A tile that left that zone keeps its thumbnail for [`LINGER`], so scrolling back and forth
//!   does not make and drop thumbnails over and over.
//! * A thumbnail is made at the size its slot has on the host output, in pixels, and made anew
//!   when that changes (the host's scale changed, the dialog moved to another output) or when the
//!   tile shows another source (an output unplugged and plugged in again under its name).
//! * The thumbnail of a source that is no longer offered goes at once, and all of them go when
//!   the dialog closes.
//!
//! Until its thumbnail is first drawn, a slot shows its placeholder.
//!
//! [`Skarn::on_capture_thumbnails_updated`]: crate::state::Skarn::on_capture_thumbnails_updated
//! [`MAX_THUMBNAIL_FPS`]: crate::capture::views::MAX_THUMBNAIL_FPS

use std::{collections::HashMap, time::Duration};

use smithay::utils::{Logical, Physical, Rectangle, Size};

use super::kit::{paint::ThumbImage, Frame, Prim, Rect, ThumbKey};
use crate::capture::{CaptureSource, CaptureState, ThumbnailId, ThumbnailSpec};

/// How long a tile out of view keeps its thumbnail.
pub const LINGER: Duration = Duration::from_secs(2);

/// How many times a second the picker's thumbnails are drawn at most: a picker shows a dozen of
/// them at once, so it keeps the rate it always had when the capture subsystem's cap went to 30
/// for the panel's hover previews (03 C15).
pub const PICKER_FPS: u32 = 15;

/// A picture slot that gets a thumbnail: the key of its picture, and its size in pixels on the
/// host output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Slot {
    pub key: ThumbKey,
    pub size: Size<i32, Physical>,
}

/// The picture slots of `frame`, laid out for a host output at `scale`, that get a thumbnail
/// (see the module documentation), in the frame's order and each picture once: every slot
/// outside a scroll view, and inside one those whose tile (the widget the slot is part of) is
/// in its viewport or less than the tile's own height above or below it.
pub fn in_view(frame: &Frame, scale: f64) -> Vec<Slot> {
    let mut slots: Vec<Slot> = Vec::new();
    for prim in &frame.prims {
        let Prim::Thumb {
            key,
            rect,
            source,
            clip,
            ..
        } = prim
        else {
            continue;
        };
        if slots.iter().any(|slot| slot.key == *source) {
            continue;
        }
        let near = match clip {
            None => true,
            Some(viewport) => {
                let tile = frame.stop_of(key.0).map_or(*rect, |stop| stop.rect);
                tile.overlaps(reach(*viewport, tile.size.h))
            }
        };
        if near {
            slots.push(Slot {
                key: *source,
                size: pixels(rect.size, scale),
            });
        }
    }
    slots
}

/// `viewport` grown by `by` above and below.
fn reach(viewport: Rect, by: i32) -> Rect {
    Rectangle::new(
        (viewport.loc.x, viewport.loc.y - by).into(),
        (viewport.size.w, viewport.size.h + 2 * by).into(),
    )
}

/// The size in pixels of a slot of logical `size` at `scale`. Where the slot is does not count:
/// the painter's rounding of its corners makes it a pixel larger or smaller here and there at a
/// fractional scale, and a thumbnail made anew at every such pixel would flicker as the list
/// scrolls.
fn pixels(size: Size<i32, Logical>, scale: f64) -> Size<i32, Physical> {
    size.to_f64().to_physical(scale).to_i32_round()
}

/// The thumbnails of a dialog's picture slots (see the module documentation).
#[derive(Debug)]
pub struct ThumbSet {
    thumbs: HashMap<ThumbKey, Thumb>,
    /// How many times a second its thumbnails are drawn at most.
    max_fps: u32,
    /// Whether a window marked "no screen cast" is black in its thumbnails
    /// ([`ThumbnailSpec::shield`]).
    shield: bool,
}

/// The picker's: [`PICKER_FPS`], and what it offers to share is shown as it would be sent, so a
/// window marked "no screen cast" is black in it.
impl Default for ThumbSet {
    fn default() -> Self {
        ThumbSet {
            shield: true,
            ..ThumbSet::with_fps(PICKER_FPS)
        }
    }
}

/// The thumbnail of one slot.
#[derive(Debug)]
struct Thumb {
    id: ThumbnailId,
    /// What it shows.
    source: CaptureSource,
    /// The box it was made for, in pixels.
    size: Size<i32, Physical>,
    /// When its slot was last in view.
    seen: Duration,
}

impl ThumbSet {
    /// A set whose thumbnails are drawn `max_fps` times a second at most (the capture subsystem
    /// caps it at [`MAX_THUMBNAIL_FPS`](crate::capture::views::MAX_THUMBNAIL_FPS)).
    pub fn with_fps(max_fps: u32) -> ThumbSet {
        ThumbSet {
            thumbs: HashMap::new(),
            max_fps,
            shield: false,
        }
    }

    /// Brings the thumbnails in step at `now`: `slots` are in view ([`in_view`]), `sources` what
    /// each tile the dialog offers shows, by the key of its picture (the tile of a source that is
    /// gone has none). Makes thumbnails in `capture` for the slots in view that have none, anew
    /// for those that have one of another size or source, and drops those of tiles no longer
    /// offered and of tiles out of view for longer than [`LINGER`].
    pub fn update(
        &mut self,
        capture: &mut CaptureState,
        slots: &[Slot],
        sources: &[(ThumbKey, CaptureSource)],
        now: Duration,
    ) {
        let source_of = |key: ThumbKey| {
            sources
                .iter()
                .find(|(offered, _)| *offered == key)
                .map(|(_, source)| source)
        };
        self.thumbs.retain(|key, thumb| {
            let offered = source_of(*key).is_some();
            if !offered {
                capture.thumbnail_destroy(thumb.id);
            }
            offered
        });
        for slot in slots {
            let Some(source) = source_of(slot.key) else {
                continue;
            };
            let current = self
                .thumbs
                .get_mut(&slot.key)
                .filter(|thumb| thumb.source == *source && thumb.size == slot.size);
            if let Some(thumb) = current {
                thumb.seen = now;
                continue;
            }
            let id = capture.thumbnail_create(ThumbnailSpec {
                source: source.clone(),
                max_size: slot.size,
                max_fps: self.max_fps,
                paint_cursor: false,
                shield: self.shield,
            });
            let thumb = Thumb {
                id,
                source: source.clone(),
                size: slot.size,
                seen: now,
            };
            if let Some(old) = self.thumbs.insert(slot.key, thumb) {
                capture.thumbnail_destroy(old.id);
            }
        }
        self.thumbs.retain(|_, thumb| {
            let keep = now.saturating_sub(thumb.seen) <= LINGER;
            if !keep {
                capture.thumbnail_destroy(thumb.id);
            }
            keep
        });
    }

    /// Drops every thumbnail in `capture`: the dialog closed.
    pub fn clear(&mut self, capture: &mut CaptureState) {
        for (_, thumb) in self.thumbs.drain() {
            capture.thumbnail_destroy(thumb.id);
        }
    }

    /// The picture of the slot `key`, from `capture`; `None` until its thumbnail was first drawn
    /// (the slot shows its placeholder). The picture of a source that went away shows what the
    /// source showed last, until its tile goes.
    pub fn picture<'a>(&self, key: ThumbKey, capture: &'a CaptureState) -> Option<ThumbImage<'a>> {
        let view = capture.thumbnail_view(self.thumbs.get(&key)?.id)?;
        Some(ThumbImage {
            texture: view.texture(),
            size: view.size,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use smithay::{
        input::pointer::CursorIcon,
        output::{Output, PhysicalProperties, Subpixel},
        reexports::wayland_server::Display,
    };

    use super::*;
    use crate::{
        capture::{
            policy::CapturePolicy,
            views::{Due, Throttle, MAX_THUMBNAIL_FPS},
        },
        decor::{buttons::Glyph, Rgba},
        state::Skarn,
        ui::kit::{rect, widget_id, WidgetId},
    };

    fn ms(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    fn key(n: u64) -> ThumbKey {
        ThumbKey(n)
    }

    fn size(w: i32, h: i32) -> Size<i32, Physical> {
        (w, h).into()
    }

    fn slot(n: u64, w: i32, h: i32) -> Slot {
        Slot {
            key: key(n),
            size: size(w, h),
        }
    }

    fn window(n: u64) -> CaptureSource {
        CaptureSource::Toplevel(Arc::from(format!("window{n}")))
    }

    /// Tiles 1 to `count`, tile `n` showing window `n`.
    fn windows(count: u64) -> Vec<(ThumbKey, CaptureSource)> {
        (1..=count).map(|n| (key(n), window(n))).collect()
    }

    /// A capture state without a compositor behind it: thumbnails are made and dropped, never
    /// drawn.
    struct Capture {
        _display: Display<Skarn>,
        capture: CaptureState,
    }

    impl Capture {
        fn new() -> Capture {
            let display = Display::<Skarn>::new().unwrap();
            let capture = CaptureState::new(&display.handle(), CapturePolicy::default());
            Capture {
                _display: display,
                capture,
            }
        }

        /// How many thumbnails there are.
        fn count(&self) -> usize {
            self.capture.thumbnails().count()
        }
    }

    /// The thumbnail ids of `thumbs`, by slot.
    fn ids(thumbs: &ThumbSet) -> HashMap<ThumbKey, ThumbnailId> {
        thumbs.thumbs.iter().map(|(key, thumb)| (*key, thumb.id)).collect()
    }

    /// A list of `count` tiles, `tile` pixels high and 16 apart, in a scroll view showing 400
    /// pixels from y 100 of the card, scrolled by `offset`: tile `n` (from 1) shows picture `n`
    /// in a slot 124 high at its top.
    fn list(count: u64, tile: i32, offset: i32) -> Frame {
        let mut frame = Frame::new((600, 700).into());
        let viewport = rect(20, 100, 560, 400);
        frame.clipped(widget_id("list"), viewport, |frame| {
            for n in 1..=count {
                let id: WidgetId = widget_id(&format!("tile/{n}"));
                let r = rect(28, 108 + (n as i32 - 1) * (tile + 16) - offset, 220, tile);
                frame.fill((id, 0), r, Rgba::rgb(30, 30, 34), [0.0; 4]);
                let slot = rect(r.loc.x + 6, r.loc.y + 6, 208, 124);
                frame.thumb((id, 1), slot, key(n), [4.0; 4], Glyph::Window, Rgba::rgb(140, 140, 148));
                frame.hit(id, r, CursorIcon::Pointer);
                frame.stop(id, r);
            }
        });
        frame
    }

    fn keys(slots: &[Slot]) -> Vec<u64> {
        slots.iter().map(|slot| slot.key.0).collect()
    }

    #[test]
    fn tiles_in_view_and_a_row_around_it_get_pictures() {
        // Tiles 160 high, one every 176 from y 108: the viewport (y 100 to 500) shows tiles 1 to 3
        // (tile 3 from 460 to 620 in part); tile 4 (636) starts less than a tile's height below
        // it, tile 5 (812) does not.
        assert_eq!(keys(&in_view(&list(8, 160, 0), 1.0)), [1, 2, 3, 4]);
        // Scrolled by 480: tiles 3 (-20 to 140) to 5 (332 to 492) show; tile 2 (-196 to -36)
        // ends less than a tile's height above the viewport and tile 6 (508) starts less than
        // one below it; tiles 1 (-372 to -212) and 7 (684) are further.
        assert_eq!(keys(&in_view(&list(8, 160, 480), 1.0)), [2, 3, 4, 5, 6]);
        // Scrolled to the end: tiles 6 to 8 show, tile 5 (-188 to -28) is near.
        assert_eq!(keys(&in_view(&list(8, 160, 1000), 1.0)), [5, 6, 7, 8]);

        // A tile that only touches the zone is out: with tiles 172 high, tile 4 starts at 672,
        // where the zone ends (500 + 172); with tiles 171 high it starts at 669, inside it.
        assert_eq!(keys(&in_view(&list(8, 172, 0), 1.0)), [1, 2, 3]);
        assert_eq!(keys(&in_view(&list(8, 171, 0), 1.0)), [1, 2, 3, 4]);

        // Slots are sized in the host's pixels, wherever they are.
        let slots = in_view(&list(2, 160, 0), 1.5);
        assert_eq!(slots[0].size, size(312, 186));
        assert_eq!(slots[1].size, slots[0].size, "scrolling never changes a slot's size");
        assert_eq!(in_view(&list(2, 160, 7), 1.5)[0].size, size(312, 186));
    }

    #[test]
    fn slots_outside_a_scroll_view_always_show_and_count_once() {
        let thumb = |frame: &mut Frame, id: &str, r: Rect, n: u64| {
            let colour = Rgba::rgb(1, 1, 1);
            frame.thumb((widget_id(id), 0), r, key(n), [0.0; 4], Glyph::Monitor, colour);
        };
        let mut frame = Frame::new((400, 300).into());
        thumb(&mut frame, "a", rect(10, 10, 100, 60), 1);
        thumb(&mut frame, "b", rect(200, 10, 100, 60), 1);
        // Without a stop the slot is its own tile: 60 high, 300 below a viewport ending at 100.
        frame.clipped(widget_id("list"), rect(0, 50, 400, 50), |frame| {
            thumb(frame, "c", rect(10, 400, 100, 60), 2);
            thumb(frame, "d", rect(10, 140, 100, 60), 3);
        });
        let slots = in_view(&frame, 2.0);
        assert_eq!(slots, [slot(1, 200, 120), slot(3, 200, 120)]);
    }

    #[test]
    fn thumbnails_follow_the_tiles_in_view() {
        let mut capture = Capture::new();
        let mut thumbs = ThumbSet::default();
        let sources = windows(6);
        let (a, b) = (slot(1, 208, 124), slot(2, 208, 124));
        thumbs.update(&mut capture.capture, &[a, b], &sources, ms(0));
        assert_eq!(capture.count(), 2, "one thumbnail a slot in view");
        assert!(thumbs.picture(key(1), &capture.capture).is_none(), "not drawn yet");
        assert!(thumbs.picture(key(3), &capture.capture).is_none(), "no thumbnail");
        let first = ids(&thumbs);

        // The same slots again: nothing is made anew.
        thumbs.update(&mut capture.capture, &[a, b], &sources, ms(250));
        assert_eq!(ids(&thumbs), first);
        assert_eq!(capture.count(), 2);

        // Scrolled: slot 3 comes, slot 1 leaves the zone but keeps its thumbnail a while.
        let c = slot(3, 208, 124);
        thumbs.update(&mut capture.capture, &[b, c], &sources, ms(500));
        assert_eq!(capture.count(), 3);
        thumbs.update(&mut capture.capture, &[b, c], &sources, ms(250 + 2000));
        assert_eq!(ids(&thumbs)[&key(1)], first[&key(1)], "in view 2 s ago");
        thumbs.update(&mut capture.capture, &[b, c], &sources, ms(251 + 2000));
        assert!(
            !thumbs.thumbs.contains_key(&key(1)),
            "out of view for longer than LINGER"
        );
        assert_eq!(capture.count(), 2);

        thumbs.clear(&mut capture.capture);
        assert_eq!(capture.count(), 0, "all dropped when the dialog closes");
        assert!(thumbs.thumbs.is_empty());
    }

    #[test]
    fn scrolling_back_and_forth_keeps_the_thumbnails() {
        let mut capture = Capture::new();
        let mut thumbs = ThumbSet::default();
        let sources = windows(12);
        // A window of four slots sliding up and down the list every tick, never resting for 2 s
        // anywhere: every slot it touched keeps the thumbnail it got the first time.
        let window_at = |top: u64| (top..top + 4).map(|n| slot(n, 208, 124)).collect::<Vec<_>>();
        let mut made = HashMap::new();
        for (tick, top) in [1, 3, 5, 3, 1, 2, 4, 5, 3, 1].into_iter().enumerate() {
            thumbs.update(&mut capture.capture, &window_at(top), &sources, ms(tick as u64 * 150));
            for (key, id) in ids(&thumbs) {
                assert_eq!(*made.entry(key).or_insert(id), id, "{key:?} made anew at tick {tick}");
            }
        }
        assert_eq!(capture.count(), 8, "slots 1 to 8, each made once");
    }

    #[test]
    fn a_new_size_or_source_makes_a_thumbnail_anew() {
        let mut capture = Capture::new();
        let mut thumbs = ThumbSet::default();
        let output = Output::new(
            "DP-1".into(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: String::new(),
                model: String::new(),
                serial_number: String::new(),
            },
        );
        let mut sources = vec![(key(1), CaptureSource::Output(output.downgrade())), (key(2), window(2))];
        let slots = [slot(1, 220, 124), slot(2, 184, 116)];
        thumbs.update(&mut capture.capture, &slots, &sources, ms(0));
        let first = ids(&thumbs);

        // The host's scale went from 1 to 1.5: every slot is larger in pixels.
        let larger = [slot(1, 330, 186), slot(2, 276, 174)];
        thumbs.update(&mut capture.capture, &larger, &sources, ms(250));
        let second = ids(&thumbs);
        assert!(first.iter().all(|(key, id)| second[key] != *id), "made anew");
        assert_eq!(capture.count(), 2, "the old ones dropped");
        assert_eq!(thumbs.thumbs[&key(1)].size, size(330, 186));

        // DP-1 was unplugged and plugged in again: the same tile, another output.
        let again = Output::new("DP-1".into(), output.physical_properties());
        sources[0].1 = CaptureSource::Output(again.downgrade());
        thumbs.update(&mut capture.capture, &larger, &sources, ms(500));
        let third = ids(&thumbs);
        assert_ne!(third[&key(1)], second[&key(1)]);
        assert_eq!(third[&key(2)], second[&key(2)]);
        assert_eq!(capture.count(), 2);
    }

    #[test]
    fn thumbnail_cap_is_30_and_picker_keeps_15() {
        // The capture subsystem draws a thumbnail 30 times a second at most (03 C15)...
        assert_eq!(MAX_THUMBNAIL_FPS, 30);
        let start = std::time::Instant::now();
        let mut fast = Throttle::new(60);
        fast.updated(start, true);
        fast.mark_dirty();
        assert_eq!(fast.due(start), Due::At(start + Duration::from_secs(1) / 30));
        // ...while the picker keeps asking for 15, and a set may ask for the cap.
        assert_eq!(PICKER_FPS, 15);
        assert_eq!(ThumbSet::default().max_fps, 15);
        assert_eq!(ThumbSet::with_fps(MAX_THUMBNAIL_FPS).max_fps, 30);
        let mut picker = Throttle::new(ThumbSet::default().max_fps);
        picker.updated(start, true);
        picker.mark_dirty();
        assert_eq!(picker.due(start), Due::At(start + Duration::from_secs(1) / 15));
    }

    #[test]
    fn a_source_that_goes_drops_its_thumbnail_at_once() {
        let mut capture = Capture::new();
        let mut thumbs = ThumbSet::default();
        let slots = [slot(1, 208, 124), slot(2, 208, 124), slot(3, 208, 124)];
        thumbs.update(&mut capture.capture, &slots, &windows(3), ms(0));
        assert_eq!(capture.count(), 3);
        // Window 2 closed: its tile goes with the next refresh, and its slot is still in the
        // layout until then.
        let sources: Vec<_> = windows(3).into_iter().filter(|(key, _)| key.0 != 2).collect();
        thumbs.update(&mut capture.capture, &slots, &sources, ms(10));
        assert_eq!(capture.count(), 2);
        assert!(!thumbs.thumbs.contains_key(&key(2)));
        // Nothing offered at all (the picker shows windows only, and every window closed).
        thumbs.update(&mut capture.capture, &slots, &[], ms(20));
        assert_eq!(capture.count(), 0);
    }
}
