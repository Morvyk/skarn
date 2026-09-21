//! The buffers a capture writes into, and what each of them lacks.
//!
//! A capture rotates through several buffers, and the compositor writes only what changed into
//! the one it captures into (ext-image-copy-capture's `damage_buffer`: the client names what the
//! buffer is behind by, the compositor updates at least that and what changed since its last
//! frame). So every buffer carries its own [`Damage`]: all of it until it was first written
//! into, and afterwards the union of the damage of every frame delivered into another buffer
//! since. [`Slots::delivered`] keeps that account.
//!
//! A buffer's pixels live in [`Memory`]: a memfd (`shm.rs`) or a GBM dma-buf (`dmabuf.rs`).
//! Where a buffer comes from is its owner's business: the capture engine allocates its own shm
//! buffers for the debug tools, a PipeWire stream allocates them when it negotiated them and
//! hands them to the capture. The `wl_buffer` is optional because a dma-buf is imported
//! asynchronously: a slot without one waits until Skarn made it.

use std::collections::BTreeMap;
use std::fmt;

use wayland_client::protocol::wl_buffer::WlBuffer;

use super::constraints::Constraints;
use super::dmabuf::DmabufBuffer;
use super::shm::ShmBuffer;

/// A rectangle in buffer pixels, as damage events and requests carry it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, width: i32, height: i32) -> Self {
        Rect { x, y, width, height }
    }

    /// All of a buffer of `size`.
    pub fn of_size((width, height): (u32, u32)) -> Self {
        let clamp = |length: u32| i32::try_from(length).unwrap_or(i32::MAX);
        Rect::new(0, 0, clamp(width), clamp(height))
    }

    /// The part of the rectangle inside a buffer of `size`, if any.
    pub fn clip(self, (width, height): (u32, u32)) -> Option<Rect> {
        let left = i64::from(self.x).max(0);
        let top = i64::from(self.y).max(0);
        let right = self.right().min(i64::from(width));
        let bottom = self.bottom().min(i64::from(height));
        // Within the buffer, and a buffer's sides fit an i32 (wl_shm and linux-dmabuf say so).
        (right > left && bottom > top)
            .then(|| Rect::new(left as i32, top as i32, (right - left) as i32, (bottom - top) as i32))
    }

    /// The smallest rectangle holding both.
    pub fn bounding(self, other: Rect) -> Rect {
        let left = self.x.min(other.x);
        let top = self.y.min(other.y);
        let right = self.right().max(other.right());
        let bottom = self.bottom().max(other.bottom());
        Rect::new(
            left,
            top,
            (right - i64::from(left)) as i32,
            (bottom - i64::from(top)) as i32,
        )
    }

    /// Whether `other` lies inside this rectangle.
    pub fn contains(self, other: Rect) -> bool {
        self.x <= other.x && self.y <= other.y && self.right() >= other.right() && self.bottom() >= other.bottom()
    }

    fn right(self) -> i64 {
        i64::from(self.x) + i64::from(self.width)
    }

    fn bottom(self) -> i64 {
        i64::from(self.y) + i64::from(self.height)
    }
}

impl fmt::Display for Rect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{},{} {}x{}", self.x, self.y, self.width, self.height)
    }
}

/// At most `max` rectangles for `rects`: those beyond the `max - 1`th are merged into the last
/// one, as xdg-desktop-portal-wlr does for PipeWire's damage metadata (the rest of the list
/// stays exact, and the merged one still covers everything).
pub fn merge_overflow(rects: impl IntoIterator<Item = Rect>, max: usize) -> Vec<Rect> {
    let max = max.max(1);
    let mut merged: Vec<Rect> = Vec::new();
    for rect in rects {
        if merged.len() < max {
            merged.push(rect);
        } else if let Some(last) = merged.last_mut() {
            *last = last.bounding(rect);
        }
    }
    merged
}

/// What a buffer is behind by: the parts of the source that changed since the compositor last
/// wrote into it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Damage {
    /// All of it: a buffer never written into.
    Full,
    /// These rectangles, inside the buffer; none when the buffer is up to date.
    Rects(Vec<Rect>),
}

impl Damage {
    /// The most rectangles kept for one buffer; more are merged ([`merge_overflow`]), which
    /// costs the compositor a larger copy but never a missed change. Skarn merges its own
    /// damage into a few rectangles anyway.
    pub const MAX_RECTS: usize = 16;

    /// Up to date.
    pub fn none() -> Self {
        Damage::Rects(Vec::new())
    }

    /// Whether nothing is missing.
    pub fn is_empty(&self) -> bool {
        matches!(self, Damage::Rects(rects) if rects.is_empty())
    }

    /// Adds `rect` of a buffer of `size`: clipped to the buffer, dropped when already covered,
    /// and the whole buffer once it covers that.
    pub fn add(&mut self, rect: Rect, size: (u32, u32)) {
        let Damage::Rects(rects) = self else {
            return;
        };
        let Some(rect) = rect.clip(size) else {
            return;
        };
        if rect == Rect::of_size(size) {
            *self = Damage::Full;
        } else if !rects.iter().any(|known| known.contains(rect)) {
            rects.retain(|known| !rect.contains(*known));
            rects.push(rect);
            if rects.len() > Damage::MAX_RECTS {
                *rects = merge_overflow(rects.drain(..), Damage::MAX_RECTS);
            }
        }
    }

    /// The rectangles to send for a buffer of `size`.
    pub fn rects(&self, size: (u32, u32)) -> Vec<Rect> {
        match self {
            Damage::Full => vec![Rect::of_size(size)],
            Damage::Rects(rects) => rects.clone(),
        }
    }
}

/// Where a buffer's pixels live.
#[derive(Debug)]
pub enum Memory {
    /// A memfd shared through `wl_shm`.
    Shm(ShmBuffer),
    /// A dma-buf imported through linux-dmabuf, never read by the portal.
    Dmabuf(DmabufBuffer),
}

impl Memory {
    /// The DRM fourcc of the pixels (`wl_shm`'s codes 0 and 1 mapped to theirs).
    pub fn fourcc(&self) -> u32 {
        match self {
            Memory::Shm(buffer) => buffer.fourcc(),
            Memory::Dmabuf(buffer) => buffer.fourcc(),
        }
    }

    /// Width and height in pixels.
    pub fn size(&self) -> (u32, u32) {
        match self {
            Memory::Shm(buffer) => buffer.size(),
            Memory::Dmabuf(buffer) => buffer.size(),
        }
    }
}

/// One buffer a capture writes into.
#[derive(Debug)]
pub struct BufferSlot {
    /// The buffer as the compositor knows it: `None` while it is being imported.
    wl_buffer: Option<WlBuffer>,
    memory: Memory,
    /// Width and height in pixels.
    size: (u32, u32),
    damage: Damage,
}

impl BufferSlot {
    /// A shm buffer, never written into.
    pub fn shm(buffer: ShmBuffer, wl_buffer: WlBuffer) -> Self {
        BufferSlot {
            size: buffer.size(),
            wl_buffer: Some(wl_buffer),
            memory: Memory::Shm(buffer),
            damage: Damage::Full,
        }
    }

    /// A dma-buf, never written into, whose `wl_buffer` Skarn has yet to make
    /// ([`set_wl_buffer`](BufferSlot::set_wl_buffer)).
    pub fn dmabuf(buffer: DmabufBuffer) -> Self {
        BufferSlot {
            size: buffer.size(),
            wl_buffer: None,
            memory: Memory::Dmabuf(buffer),
            damage: Damage::Full,
        }
    }

    /// The buffer to attach, once the compositor has it.
    pub fn wl_buffer(&self) -> Option<&WlBuffer> {
        self.wl_buffer.as_ref()
    }

    /// The compositor made the buffer's `wl_buffer`: it can be captured into.
    pub fn set_wl_buffer(&mut self, wl_buffer: WlBuffer) {
        if let Some(old) = self.wl_buffer.replace(wl_buffer) {
            old.destroy();
        }
    }

    pub fn memory(&self) -> &Memory {
        &self.memory
    }

    /// Width and height in pixels.
    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    /// What the buffer is behind by.
    pub fn damage(&self) -> &Damage {
        &self.damage
    }

    /// Whether the compositor accepts this buffer under `constraints`: the size matches, and so
    /// does the format (for a dma-buf, with its modifier and on its device).
    pub fn fits(&self, constraints: &Constraints) -> bool {
        self.size == constraints.size
            && match &self.memory {
                Memory::Shm(buffer) => constraints.offers_shm(buffer.format()),
                Memory::Dmabuf(buffer) => constraints.offers_dmabuf(buffer.dev(), buffer.fourcc(), buffer.modifier()),
            }
    }
}

impl Drop for BufferSlot {
    /// Destroys the `wl_buffer` before the memory goes: the compositor must not be left with a
    /// buffer whose memory was closed.
    fn drop(&mut self) {
        if let Some(wl_buffer) = self.wl_buffer.take() {
            wl_buffer.destroy();
        }
    }
}

/// Identifies one buffer of a capture.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SlotKey(u64);

impl fmt::Display for SlotKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "buffer {}", self.0)
    }
}

/// The buffers of one capture, with their damage.
#[derive(Debug, Default)]
pub struct Slots {
    slots: BTreeMap<SlotKey, BufferSlot>,
    next: u64,
}

impl Slots {
    /// Adds a buffer and returns its key.
    pub fn insert(&mut self, slot: BufferSlot) -> SlotKey {
        self.next += 1;
        let key = SlotKey(self.next);
        self.slots.insert(key, slot);
        key
    }

    /// Takes a buffer out; dropping it destroys it.
    pub fn remove(&mut self, key: SlotKey) -> Option<BufferSlot> {
        self.slots.remove(&key)
    }

    pub fn get(&self, key: SlotKey) -> Option<&BufferSlot> {
        self.slots.get(&key)
    }

    pub fn get_mut(&mut self, key: SlotKey) -> Option<&mut BufferSlot> {
        self.slots.get_mut(&key)
    }

    pub fn len(&self) -> usize {
        self.slots.len()
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// The buffers in the order they were added.
    pub fn iter(&self) -> impl Iterator<Item = (SlotKey, &BufferSlot)> {
        self.slots.iter().map(|(key, slot)| (*key, slot))
    }

    /// A frame with `damage` (what changed since the previous frame) is ready in `key`: that
    /// buffer is up to date, and every other one lacks `damage` too.
    pub fn delivered(&mut self, key: SlotKey, damage: &[Rect]) {
        for (other, slot) in &mut self.slots {
            if *other == key {
                slot.damage = Damage::none();
            } else {
                for rect in damage {
                    slot.damage.add(*rect, slot.size);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use wayland_client::protocol::wl_shm::Format;

    use super::*;

    const SIZE: (u32, u32) = (100, 50);

    /// A buffer without a `wl_buffer`, as one being imported.
    fn slot(size: (u32, u32)) -> BufferSlot {
        let buffer = ShmBuffer::new(size.0, size.1, Format::Xrgb8888).unwrap();
        BufferSlot {
            size: buffer.size(),
            wl_buffer: None,
            memory: Memory::Shm(buffer),
            damage: Damage::Full,
        }
    }

    #[test]
    fn rects_clip_merge_and_contain() {
        let rect = Rect::new(-10, 40, 30, 30);
        assert_eq!(rect.clip(SIZE), Some(Rect::new(0, 40, 20, 10)));
        assert_eq!(Rect::new(100, 0, 5, 5).clip(SIZE), None, "beside the buffer");
        assert_eq!(Rect::new(10, 10, 0, 5).clip(SIZE), None, "empty");
        assert_eq!(
            Rect::new(0, 0, i32::MAX, i32::MAX).clip(SIZE),
            Some(Rect::of_size(SIZE))
        );
        assert_eq!(
            Rect::new(10, 10, 5, 5).bounding(Rect::new(30, 0, 10, 20)),
            Rect::new(10, 0, 30, 20)
        );
        assert!(Rect::new(0, 0, 10, 10).contains(Rect::new(2, 2, 8, 8)));
        assert!(!Rect::new(0, 0, 10, 10).contains(Rect::new(2, 2, 9, 8)));
        assert_eq!(Rect::new(1, 2, 3, 4).to_string(), "1,2 3x4");
    }

    #[test]
    fn overflowing_rects_merge_into_the_last() {
        let rects: Vec<Rect> = (0..20).map(|i| Rect::new(i * 10, i, 5, 5)).collect();
        let merged = merge_overflow(rects.iter().copied(), 16);
        assert_eq!(merged.len(), 16);
        assert_eq!(merged[..15], rects[..15], "the first ones stay exact");
        assert_eq!(merged[15], Rect::new(150, 15, 45, 9), "the last covers the rest");
        assert_eq!(merge_overflow(rects[..3].iter().copied(), 16), rects[..3]);
        assert_eq!(merge_overflow([], 16), []);
    }

    #[test]
    fn damage_accumulates_without_duplicates() {
        let mut damage = Damage::none();
        assert!(damage.is_empty());
        damage.add(Rect::new(10, 10, 10, 10), SIZE);
        damage.add(Rect::new(12, 12, 2, 2), SIZE);
        assert_eq!(damage, Damage::Rects(vec![Rect::new(10, 10, 10, 10)]), "covered");
        damage.add(Rect::new(0, 0, 30, 30), SIZE);
        assert_eq!(damage, Damage::Rects(vec![Rect::new(0, 0, 30, 30)]), "covers the older");
        damage.add(Rect::new(90, 45, 20, 20), SIZE);
        assert_eq!(damage.rects(SIZE), [Rect::new(0, 0, 30, 30), Rect::new(90, 45, 10, 5)]);
        damage.add(Rect::new(200, 200, 5, 5), SIZE);
        assert_eq!(damage.rects(SIZE).len(), 2, "outside the buffer");
        damage.add(Rect::new(-5, -5, 200, 200), SIZE);
        assert_eq!(damage, Damage::Full);
        damage.add(Rect::new(1, 1, 1, 1), SIZE);
        assert_eq!(damage.rects(SIZE), [Rect::of_size(SIZE)]);
    }

    #[test]
    fn damage_overflow_keeps_every_change() {
        let mut damage = Damage::none();
        for i in 0..40 {
            damage.add(Rect::new(i * 2, i, 1, 1), SIZE);
        }
        let rects = damage.rects(SIZE);
        assert_eq!(rects.len(), Damage::MAX_RECTS);
        for i in 0..40 {
            let point = Rect::new(i * 2, i, 1, 1);
            assert!(rects.iter().any(|rect| rect.contains(point)), "{point} lost");
        }
    }

    /// Three buffers in rotation, as a stream uses them: each one is sent what changed since
    /// it was last written, and a new one everything.
    #[test]
    fn damage_accumulates_across_three_slots() {
        let mut slots = Slots::default();
        let [a, b, c] = [(); 3].map(|()| slots.insert(slot(SIZE)));
        let damage = |slots: &Slots, key| slots.get(key).unwrap().damage().rects(SIZE);
        let full = vec![Rect::of_size(SIZE)];
        assert_eq!(
            [damage(&slots, a), damage(&slots, b), damage(&slots, c)],
            [full.clone(), full.clone(), full.clone()]
        );

        // The first frame (full damage) into a: a is up to date, b and c were never written.
        slots.delivered(a, &full);
        assert_eq!(damage(&slots, a), []);
        assert_eq!(damage(&slots, b), full);

        let r1 = Rect::new(0, 0, 10, 10);
        let r2 = Rect::new(50, 20, 5, 5);
        let r3 = Rect::new(90, 40, 10, 10);
        slots.delivered(b, &[r1]);
        slots.delivered(c, &[r2]);
        assert_eq!(damage(&slots, a), [r1, r2]);
        assert_eq!(damage(&slots, b), [r2]);
        assert_eq!(damage(&slots, c), []);

        slots.delivered(a, &[r3]);
        assert_eq!(damage(&slots, a), []);
        assert_eq!(damage(&slots, b), [r2, r3]);
        assert_eq!(damage(&slots, c), [r3]);

        // A frame without damage (an unchanged source) changes nobody's debt.
        slots.delivered(b, &[]);
        assert_eq!(damage(&slots, b), []);
        assert_eq!(damage(&slots, c), [r3]);

        // A buffer that joins later knows nothing.
        let d = slots.insert(slot(SIZE));
        assert_eq!(damage(&slots, d), full);
        assert_eq!(slots.len(), 4);
        assert!(slots.remove(d).is_some());
        assert!(slots.get(d).is_none());
        assert_eq!(slots.iter().map(|(key, _)| key).collect::<Vec<_>>(), [a, b, c]);
    }

    #[test]
    fn slots_fit_constraints_by_size_and_format() {
        let buffer = slot(SIZE);
        let mut constraints = Constraints {
            size: SIZE,
            shm_formats: vec![Format::Xrgb8888.into(), Format::Argb8888.into()],
            dmabuf_device: None,
            dmabuf_formats: Vec::new(),
        };
        assert!(buffer.fits(&constraints));
        constraints.shm_formats = vec![Format::Argb8888.into()];
        assert!(!buffer.fits(&constraints), "format withdrawn");
        constraints.shm_formats = vec![Format::Xrgb8888.into()];
        constraints.size = (101, 50);
        assert!(!buffer.fits(&constraints), "resized");
        assert_eq!(buffer.memory().fourcc(), u32::from_le_bytes(*b"XR24"));
        assert_eq!(buffer.memory().size(), SIZE);
    }

    /// A dma-buf fits by its layout, modifier and device, and is captured into only once its
    /// `wl_buffer` exists.
    #[test]
    fn dmabufs_fit_by_layout_modifier_and_device() {
        use super::super::constraints::DmabufFormat;
        use super::super::dmabuf::testing::{BLOCK_LINEAR, XR24, nvidia};

        const NODE: u64 = (226 << 8) | 128;
        let (device, _) = nvidia(NODE);
        let slot = BufferSlot::dmabuf(device.allocate(XR24, SIZE, &[BLOCK_LINEAR]).unwrap());
        assert!(slot.wl_buffer().is_none(), "imported later");
        assert_eq!(slot.damage(), &Damage::Full);
        assert_eq!((slot.size(), slot.memory().fourcc()), (SIZE, XR24));
        let mut constraints = Constraints {
            size: SIZE,
            shm_formats: vec![Format::Xrgb8888.into()],
            dmabuf_device: Some(NODE),
            dmabuf_formats: vec![DmabufFormat {
                fourcc: XR24,
                modifiers: vec![0, BLOCK_LINEAR],
            }],
        };
        assert!(slot.fits(&constraints));
        constraints.dmabuf_formats[0].modifiers = vec![0];
        assert!(!slot.fits(&constraints), "modifier withdrawn");
        constraints.dmabuf_formats[0].modifiers = vec![BLOCK_LINEAR];
        constraints.dmabuf_device = Some(NODE + 1);
        assert!(!slot.fits(&constraints), "another device");
        constraints.dmabuf_device = None;
        assert!(!slot.fits(&constraints), "shm only");
        let mut slots = Slots::default();
        let key = slots.insert(slot);
        assert!(slots.get_mut(key).is_some_and(|slot| slot.wl_buffer().is_none()));
    }
}
