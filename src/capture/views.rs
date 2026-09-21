//! Views: offscreen images that keep showing a scene, and the mirrors the workspace is composed
//! of.
//!
//! A [`SceneView`] is a texture a damage tracker keeps up to date with an element list: each
//! update redraws only what changed since the last one, and records that change as the texture's
//! damage. Whatever draws the texture in its turn (through [`SceneView::element`]) therefore sees
//! exactly the part of it that changed, the way it sees a client surface's damage: a damage
//! tracker drawing the view redraws, and reports, no more than that.
//!
//! # Mirrors
//!
//! The workspace, the portal's "All monitors", is every output at once in the global layout.
//! It is composed of one mirror per output ([`Mirrors`]): a view of the output's scene at the
//! output's own resolution and scale, upright and in sRGB like every capture, without the
//! pointer. The workspace capture draws each mirror where its output is in the layout, at the
//! workspace's scale, over opaque black, and the pointer in front ([`workspace_scene`]).
//!
//! Drawing the outputs' element lists straight into the workspace instead would go wrong where
//! the outputs do not simply tile the layout. A window spanning two outputs is in both lists:
//! drawn from both, a translucent window would be blended twice where the outputs meet or
//! overlap. And a window hanging into the gap between differently sized outputs would show there,
//! although no screen shows it. A mirror is exactly what one screen shows, cut at that screen's
//! edges, for one extra damage-only draw per repaint of the output.
//!
//! A mirror is brought up to date whenever its output repaints while a session captures the
//! workspace ([`Skarn::capture_after_output_render`]), whether a workspace frame is pending or
//! not: an output that goes idle afterwards would otherwise keep a stale mirror, and the
//! workspace would show the stale content for as long as nothing changes on that output. The
//! workspace frames themselves are drawn in the capture pass ([`Skarn::capture_workspace`]),
//! when a mirror changed or the pointer moved. A frame drawn while an output has no mirror yet
//! (the workspace capture just began, or the output was just plugged in) waits for it for
//! [`MIRROR_WAIT`] at most, and the output is asked to repaint; an output that still has none
//! by then is black in the frame. Mirrors go with their output, and all of them with the last
//! workspace session: each holds a whole output's worth of video memory.
//!
//! [`workspace_scene`]: super::scene::workspace_scene
//! [`Skarn::capture_after_output_render`]: crate::state::Skarn::capture_after_output_render
//! [`Skarn::capture_workspace`]: crate::state::Skarn::capture_workspace

use std::{
    collections::{hash_map::Entry, HashMap},
    time::Duration,
};

use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            damage::{Error as DamageError, OutputDamageTracker},
            element::{
                texture::{TextureRenderBuffer, TextureRenderElement},
                Kind, RenderElement,
            },
            sync::SyncPoint,
            Bind, Color32F, Offscreen,
        },
    },
    output::{Output, WeakOutput},
    utils::{Buffer, Logical, Physical, Point, Rectangle, Scale, Size, Transform},
};

use crate::render::{VulkanError, VulkanRenderer, VulkanTexture};

/// How long a workspace frame waits for the mirrors of outputs that have none yet: long enough
/// for every output to repaint once, short enough to go unnoticed when one cannot.
pub const MIRROR_WAIT: Duration = Duration::from_millis(100);

/// An offscreen texture that a damage tracker keeps showing an element list (see the module
/// documentation).
#[derive(Debug)]
pub(crate) struct SceneView {
    /// The texture's size in pixels, and the size of the tracker's output.
    size: Size<i32, Physical>,
    /// The scale the elements it shows are built at.
    scale: Scale<f64>,
    /// Draws the elements into the texture, damage only once it holds a frame.
    tracker: OutputDamageTracker,
    /// The texture with the damage of every update, which elements made from it carry.
    buffer: TextureRenderBuffer<VulkanTexture>,
    /// The texture itself (the buffer does not hand it out), for reading it back.
    // Read back by the tests.
    #[cfg_attr(not(test), allow(dead_code))]
    texture: VulkanTexture,
    /// Whether an update has drawn into the texture: until then it has no content, and the
    /// first update draws it whole.
    drawn: bool,
}

impl SceneView {
    /// A view of `size` pixels showing elements built at `scale`, with nothing drawn yet.
    pub fn new(
        renderer: &mut VulkanRenderer,
        size: Size<i32, Physical>,
        scale: Scale<f64>,
    ) -> Result<Self, VulkanError> {
        let texture = renderer.create_buffer(Fourcc::Argb8888, (size.w, size.h).into())?;
        // Buffer scale 1: the buffer's logical space is its pixel space.
        let buffer = TextureRenderBuffer::from_texture(renderer, texture.clone(), 1, Transform::Normal, None);
        Ok(SceneView {
            size,
            scale,
            tracker: OutputDamageTracker::new(size, scale, Transform::Normal),
            buffer,
            texture,
            drawn: false,
        })
    }

    /// Whether this view has `size` pixels and shows elements built at `scale`.
    pub fn fits(&self, size: Size<i32, Physical>, scale: Scale<f64>) -> bool {
        self.size == size && self.scale == scale
    }

    /// Whether the texture holds a frame.
    pub fn is_drawn(&self) -> bool {
        self.drawn
    }

    /// The texture.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn texture(&self) -> &VulkanTexture {
        &self.texture
    }

    /// Draws what changed in `elements` (front to back, on `clear`) since the last update into
    /// the texture, and adds it to the texture's damage. Returns the render's sync point, or
    /// `None` when nothing changed and nothing was drawn. After a failure the next update draws
    /// the whole texture again.
    pub fn update<E: RenderElement<VulkanRenderer>>(
        &mut self,
        renderer: &mut VulkanRenderer,
        elements: &[E],
        clear: Color32F,
    ) -> Result<Option<SyncPoint>, VulkanError> {
        // Age 1: the texture holds the tracker's last frame, as nothing else draws into it.
        let age = usize::from(self.drawn);
        let tracker = &mut self.tracker;
        let mut sync = None;
        let drawn = self.buffer.render().draw(|texture| {
            let mut target = renderer.bind(texture)?;
            let result = match tracker.render_output(renderer, &mut target, age, elements, clear) {
                Ok(result) => result,
                Err(DamageError::Rendering(err)) => return Err(err),
                Err(DamageError::OutputNoMode(_)) => {
                    return Err(VulkanError::Other("view tracker without a mode".into()))
                }
            };
            let Some(damage) = result.damage else {
                return Ok(Vec::new());
            };
            // Upright, with the origin at the top-left corner: the tracker's physical
            // coordinates are the texture's pixels.
            let damage: Vec<Rectangle<i32, Buffer>> = damage
                .iter()
                .map(|rect| Rectangle::new((rect.loc.x, rect.loc.y).into(), (rect.size.w, rect.size.h).into()))
                .collect();
            sync = Some(result.sync);
            Ok(damage)
        });
        if let Err(err) = drawn {
            self.tracker = OutputDamageTracker::new(self.size, self.scale, Transform::Normal);
            self.drawn = false;
            return Err(err);
        }
        if sync.is_some() {
            self.drawn = true;
        }
        Ok(sync)
    }

    /// The whole view as an element whose top-left corner is at `location` (physical, in the
    /// target) and which is drawn at `size` (logical, scaled by the target's scale). It carries
    /// the view's damage: a damage tracker that drew an element of this view before gets only
    /// what the updates since then changed. Untagged, so drawn as sRGB SDR, which a view drawn
    /// in [`OutputColorState::SDR`](crate::color::OutputColorState::SDR) holds.
    pub fn element(
        &self,
        location: Point<f64, Physical>,
        size: Size<i32, Logical>,
    ) -> TextureRenderElement<VulkanTexture> {
        let src = Rectangle::from_size((f64::from(self.size.w), f64::from(self.size.h)).into());
        TextureRenderElement::from_texture_render_buffer(
            location,
            &self.buffer,
            None,
            Some(src),
            Some(size),
            Kind::Unspecified,
        )
    }
}

/// The mirrors of the outputs, while a session captures the workspace (see the module
/// documentation).
#[derive(Debug, Default)]
pub struct Mirrors {
    /// Each output's mirror, by output.
    views: HashMap<WeakOutput, SceneView>,
    /// A mirror was drawn since the capture pass last looked.
    changed: bool,
}

impl Mirrors {
    /// Brings the mirror of `output` up to date with `elements` (the output's scene without the
    /// pointer, built at `scale`, on `clear`), for an output of `size` pixels; makes the mirror
    /// first when the output has none of that size and scale. Returns the render's sync point,
    /// or `None` when nothing changed. A mirror that failed is dropped: the output's next repaint
    /// makes it again.
    pub(crate) fn update<E: RenderElement<VulkanRenderer>>(
        &mut self,
        renderer: &mut VulkanRenderer,
        output: &Output,
        size: Size<i32, Physical>,
        scale: Scale<f64>,
        elements: &[E],
        clear: Color32F,
    ) -> Result<Option<SyncPoint>, VulkanError> {
        let key = output.downgrade();
        let view = match self.views.entry(key.clone()) {
            Entry::Occupied(entry) if entry.get().fits(size, scale) => entry.into_mut(),
            Entry::Occupied(mut entry) => {
                // A new mode, scale or transform: the workspace draws the new mirror whole.
                entry.insert(SceneView::new(renderer, size, scale)?);
                entry.into_mut()
            }
            Entry::Vacant(entry) => entry.insert(SceneView::new(renderer, size, scale)?),
        };
        match view.update(renderer, elements, clear) {
            Ok(sync) => {
                self.changed |= sync.is_some();
                Ok(sync)
            }
            Err(err) => {
                self.views.remove(&key);
                Err(err)
            }
        }
    }

    /// The mirror of `output`, once it holds a frame.
    pub(crate) fn get(&self, output: &Output) -> Option<&SceneView> {
        self.views.get(&output.downgrade()).filter(|view| view.is_drawn())
    }

    /// Whether a mirror was drawn since this was last asked.
    pub fn take_changed(&mut self) -> bool {
        std::mem::take(&mut self.changed)
    }

    /// `output` is going away: so does its mirror.
    pub fn remove(&mut self, output: &Output) {
        self.views.remove(&output.downgrade());
    }

    /// Drops the mirrors of outputs not in `outputs` (the outputs the layout still has).
    pub fn retain(&mut self, outputs: &[Output]) {
        self.views
            .retain(|mirrored, _| outputs.iter().any(|output| output == mirrored));
    }

    /// Drops every mirror: no session captures the workspace any more.
    pub fn clear(&mut self) {
        self.views.clear();
        self.changed = false;
    }

    /// Whether there are no mirrors.
    pub fn is_empty(&self) -> bool {
        self.views.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use smithay::{
        backend::renderer::{
            element::{solid::SolidColorRenderElement, Element, Id},
            utils::CommitCounter,
            ExportMem, Texture,
        },
        output::{PhysicalProperties, Subpixel},
    };

    use super::*;
    use crate::{
        backend::render_elements::{ColorManaged, SkarnRenderElement},
        capture::{
            geometry::SourceGeometry,
            pipeline::{PaintElement, ScenePipeline},
            scene::workspace_scene,
        },
        color::{ImageDescription, OutputColorState},
    };

    /// A renderer on any Vulkan device, drawing sRGB as captures do. With `SKARN_VK_VALIDATION=1`
    /// the validation layer's messages are printed (`--nocapture`).
    fn renderer() -> VulkanRenderer {
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        let mut renderer = VulkanRenderer::new_for_any_device().expect("a Vulkan device");
        renderer.set_output_color(OutputColorState::SDR);
        renderer
    }

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Physical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    /// A solid element, `color` (premultiplied) over `area`.
    fn solid(id: &Id, area: Rectangle<i32, Physical>, color: Color32F) -> SkarnRenderElement {
        let element =
            SolidColorRenderElement::new(id.clone(), area, CommitCounter::default(), color, Kind::Unspecified);
        SkarnRenderElement::Solid(ColorManaged::new(
            element,
            ImageDescription::SDR_SRGB,
            &OutputColorState::SDR,
        ))
    }

    fn paint_list(elements: &[SkarnRenderElement]) -> Vec<PaintElement<'_>> {
        elements.iter().map(PaintElement::Scene).collect()
    }

    /// The pixels of `texture`, top-down rows, 4 bytes per pixel in memory order B, G, R, A.
    fn read(renderer: &mut VulkanRenderer, texture: &VulkanTexture) -> Vec<u8> {
        let mapping = renderer
            .copy_texture(texture, Rectangle::from_size(texture.size()), Fourcc::Argb8888)
            .unwrap();
        renderer.map_texture(&mapping).unwrap().to_vec()
    }

    /// The pixel at (`x`, `y`) of `pixels` read from a texture `width` pixels wide.
    fn pixel(pixels: &[u8], width: i32, x: i32, y: i32) -> [u8; 4] {
        let at = (y * width + x) as usize * 4;
        pixels[at..at + 4].try_into().unwrap()
    }

    /// Whether two pixels differ by at most one step per channel (sampling may round).
    fn close(a: [u8; 4], b: [u8; 4]) -> bool {
        a.iter().zip(b).all(|(a, b)| a.abs_diff(b) <= 1)
    }

    const RED: [u8; 4] = [0, 0, 255, 255];
    const BLUE: [u8; 4] = [255, 0, 0, 255];
    const BLACK: [u8; 4] = [0, 0, 0, 255];
    const WHITE: [u8; 4] = [255, 255, 255, 255];

    /// A view redraws only what changed, and hands exactly that on as the damage of the
    /// elements made from it.
    #[test]
    #[ignore = "needs a Vulkan device: cargo test -- --ignored"]
    fn a_view_draws_what_changed_and_hands_it_on_as_damage() {
        let mut renderer = renderer();
        let size = (64, 48).into();
        let mut view = SceneView::new(&mut renderer, size, Scale::from(1.0)).unwrap();
        assert!(!view.is_drawn());
        let clear = Color32F::BLACK;
        let (square, background) = (Id::new(), Id::new());
        let scene = |x, y| {
            vec![
                solid(&square, rect(x, y, 10, 10), Color32F::new(1.0, 0.0, 0.0, 1.0)),
                solid(&background, rect(0, 0, 64, 48), Color32F::new(0.0, 0.0, 1.0, 1.0)),
            ]
        };

        let first = scene(10, 10);
        assert!(view
            .update(&mut renderer, &paint_list(&first), clear)
            .unwrap()
            .is_some());
        assert!(view.is_drawn());
        let pixels = read(&mut renderer, view.texture());
        assert_eq!(pixel(&pixels, 64, 12, 12), RED);
        assert_eq!(pixel(&pixels, 64, 40, 30), BLUE);
        let seen = view.element(Point::default(), (64, 48).into()).current_commit();

        // Nothing changed: nothing is drawn, and the elements carry no new damage.
        assert!(view
            .update(&mut renderer, &paint_list(&first), clear)
            .unwrap()
            .is_none());
        assert_eq!(view.element(Point::default(), (64, 48).into()).current_commit(), seen);

        // The square moved: the old and the new place, and nothing else.
        let moved = scene(40, 20);
        assert!(view
            .update(&mut renderer, &paint_list(&moved), clear)
            .unwrap()
            .is_some());
        let element = view.element(Point::default(), (64, 48).into());
        assert_ne!(element.current_commit(), seen);
        let damage = Element::damage_since(&element, Scale::from(1.0), Some(seen));
        for place in [rect(10, 10, 10, 10), rect(40, 20, 10, 10)] {
            assert!(
                damage.iter().any(|rect| rect.contains_rect(place)),
                "{place:?} in {damage:?}"
            );
        }
        let area: i32 = damage.iter().map(|rect| rect.size.w * rect.size.h).sum();
        assert!(area < 64 * 48 / 2, "only what changed: {damage:?}");
        let pixels = read(&mut renderer, view.texture());
        assert_eq!(pixel(&pixels, 64, 12, 12), BLUE, "the old place is redrawn");
        assert_eq!(pixel(&pixels, 64, 45, 25), RED);
    }

    fn output(name: &str) -> Output {
        let properties = PhysicalProperties {
            size: (600, 340).into(),
            subpixel: Subpixel::Unknown,
            make: "Skarn".into(),
            model: "Test".into(),
        };
        Output::new(name.into(), properties)
    }

    /// Two outputs, A (64 × 48 at scale 1, at the origin) and B (logical 32 × 24 at scale 2,
    /// right of A and 16 lower), composed into the workspace at scale 2 (192 × 96 pixels) from
    /// their mirrors: each output shows once, what its mirror shows (a translucent window
    /// spanning both is blended once on either side of their edge), and the gaps above and below
    /// B are black, also where a window hangs into them.
    #[test]
    #[ignore = "needs a Vulkan device: cargo test -- --ignored"]
    fn the_workspace_shows_every_output_once_and_black_gaps() {
        let mut renderer = renderer();
        let (a, b) = (output("A"), output("B"));
        let area_a = Rectangle::<i32, Logical>::new((0, 0).into(), (64, 48).into());
        let area_b = Rectangle::<i32, Logical>::new((64, 16).into(), (32, 24).into());
        let geometry = SourceGeometry::workspace([(area_a, 1.0), (area_b, 2.0)]).unwrap();
        assert_eq!(geometry.size, (192, 96).into());

        // A translucent red window over global logical (48, 24) 32 × 8, and a white one over
        // (72, 8) 16 × 16, half of it above B: in each output's scene as the output has it, in
        // its own pixels (B's at scale 2).
        let (window, hanging, background) = (Id::new(), Id::new(), Id::new());
        let translucent = Color32F::new(0.5, 0.0, 0.0, 0.5);
        let scene_a = vec![
            solid(&window, rect(48, 24, 32, 8), translucent),
            solid(&background, rect(0, 0, 64, 48), Color32F::new(0.5, 0.5, 0.5, 1.0)),
        ];
        let scene_b = vec![
            solid(&hanging, rect(16, -16, 32, 32), Color32F::new(1.0, 1.0, 1.0, 1.0)),
            solid(&window, rect(-32, 16, 64, 16), translucent),
            solid(&background, rect(0, 0, 64, 48), Color32F::new(0.0, 0.25, 0.0, 1.0)),
        ];
        let (size, clear) = (Size::from((64, 48)), Color32F::BLACK);
        let (scale_a, scale_b) = (Scale::from(1.0), Scale::from(2.0));
        let mut mirrors = Mirrors::default();
        let drawn = mirrors.update(&mut renderer, &a, size, scale_a, &paint_list(&scene_a), clear);
        assert!(drawn.unwrap().is_some());
        let drawn = mirrors.update(&mut renderer, &b, size, scale_b, &paint_list(&scene_b), clear);
        assert!(drawn.unwrap().is_some());
        assert!(mirrors.take_changed());

        // The workspace frame, drawn as a session's first frame into a texture of its size.
        let placed = [(area_a, mirrors.get(&a).unwrap()), (area_b, mirrors.get(&b).unwrap())];
        let scene = workspace_scene(&mut renderer, &placed, &geometry, None);
        let mut pipeline = ScenePipeline::new(geometry.size, geometry.scale);
        let elements = scene.elements(false);
        let whole = vec![Rectangle::from_size(geometry.size)];
        assert_eq!(pipeline.probe(&elements, scene.clear()), Some(whole.clone()));
        let mut frame = renderer.create_buffer(Fourcc::Argb8888, (192, 96).into()).unwrap();
        {
            let mut target = renderer.bind(&mut frame).unwrap();
            let _ = pipeline
                .paint(&mut renderer, &mut target, &elements, scene.clear(), whole)
                .unwrap();
        }
        let workspace = read(&mut renderer, &frame);
        let mirror_a = read(&mut renderer, mirrors.get(&a).unwrap().texture());
        let mirror_b = read(&mut renderer, mirrors.get(&b).unwrap().texture());
        let at = |x, y| pixel(&workspace, 192, x, y);

        // A at twice its size, B at its own: exactly what the mirrors hold.
        for (x, y, mirror, mx, my) in [
            (20, 20, &mirror_a, 10, 10),  // A's background
            (110, 56, &mirror_a, 55, 28), // the window over A
            (126, 56, &mirror_a, 63, 28), // the window at A's right edge
            (129, 56, &mirror_b, 1, 24),  // the window at B's left edge
            (150, 56, &mirror_b, 22, 24), // the window over B
            (180, 70, &mirror_b, 52, 38), // B's background
        ] {
            let expected = pixel(mirror, 64, mx, my);
            assert!(
                close(at(x, y), expected),
                "({x}, {y}) is {:?}, its mirror {expected:?}",
                at(x, y)
            );
        }
        // Blended once on each side of the edge: the window is lighter than black, and B's side
        // differs from B's background by the window's one blend.
        assert_ne!(at(150, 56), at(180, 70));
        assert_ne!(at(150, 56), BLACK);
        // The gaps above and below B, where the hanging window's upper half is too.
        for (x, y) in [(150, 10), (191, 0), (160, 24), (140, 90), (191, 95)] {
            assert_eq!(at(x, y), BLACK, "gap at ({x}, {y})");
        }
        assert_eq!(at(160, 40), WHITE, "the hanging window's lower half, on B");

        // A small change on A reaches the workspace as damage on A's place only.
        let square = Id::new();
        let mut changed_a = vec![solid(&square, rect(8, 8, 4, 4), Color32F::new(0.0, 0.0, 1.0, 1.0))];
        changed_a.extend(scene_a);
        let drawn = mirrors.update(&mut renderer, &a, size, scale_a, &paint_list(&changed_a), clear);
        assert!(drawn.unwrap().is_some());
        let drawn = mirrors.update(&mut renderer, &b, size, scale_b, &paint_list(&scene_b), clear);
        assert!(drawn.unwrap().is_none(), "nothing changed on B");
        let placed = [(area_a, mirrors.get(&a).unwrap()), (area_b, mirrors.get(&b).unwrap())];
        let scene = workspace_scene(&mut renderer, &placed, &geometry, None);
        let damage = pipeline
            .probe(&scene.elements(false), scene.clear())
            .expect("A changed");
        assert!(
            damage.iter().any(|damaged| damaged.contains_rect(rect(16, 16, 8, 8))),
            "{damage:?}"
        );
        let place_a = rect(0, 0, 128, 96);
        assert!(
            damage.iter().all(|damaged| place_a.contains_rect(*damaged)),
            "only A's place: {damage:?}"
        );
        assert_eq!(
            pipeline.probe(&scene.elements(false), scene.clear()),
            None,
            "reported once"
        );
    }
}
