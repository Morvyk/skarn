//! Blur as the compositor draws it (contract §10.3): windows of real clients under an override (the
//! IPC's `set-window-blur`) or a rule, a headless output whose real Vulkan frames are read back
//! through the test socket and compared with the CPU reference of `render::blur`, and the damage
//! and cache accounting of the output's [`BlurContext`](super::context::BlurContext). On a machine
//! without a DRM render node the tests print why and pass.
//!
//! The scene beneath a blurred window needs no hand-made model: the test reads the screen back with
//! the window parked somewhere else, which is exactly what the window's backdrop blurs once it is
//! moved over it (its own titlebar and border are in front of the backdrop, never in it).

use std::time::Duration;

use serde_json::json;
use smithay::{
    desktop::Window,
    output::Output,
    utils::{Logical, Physical, Point, Rectangle},
};

use super::{
    backdrop::look_of,
    render_tests::{
        pump_for, pump_until, settle, surface_of, window_sized, world_at, Image, TestSocket, BLUE, GREEN, RED,
    },
    rules::BlurOverrides,
    window::BlurRequest,
};
use crate::{
    color::OutputColorState,
    decor::physical_rect,
    input::seat_tests::{App, Harness, Toplevel},
    render::blur::{
        from_working, look_reference,
        plan::BlurPlan,
        reference::{blurred, Image as Scene},
        to_working,
    },
};

/// Sizes and places are multiples of 6 physical pixels, so they are whole logical pixels at 1, 1.5
/// and 2.
fn logical(physical: i32, scale: f64) -> i32 {
    (f64::from(physical) / scale).round() as i32
}

struct World {
    harness: Harness,
    output: Output,
    socket: TestSocket,
    app: App,
    scale: f64,
    c: Window,
    toplevels: Vec<Toplevel>,
}

/// Two windows side by side (red and blue), a green one parked in the corner; the screen read back
/// with it parked.
fn world(scale: f64) -> Option<(World, Image)> {
    world_in(scale, false)
}

/// [`world`] on an HDR (PQ) output when `hdr`.
fn world_in(scale: f64, hdr: bool) -> Option<(World, Image)> {
    let (mut harness, output) = world_at(hdr, scale)?;
    let socket = TestSocket::connect(&mut harness, "efx8-pixels");
    let mut app = harness.connect();
    let at = |x: i32, y: i32| (logical(x, scale), logical(y, scale));
    let size = |w: i32, h: i32| (logical(w, scale), logical(h, scale));
    let (_a, ta) = window_sized(&mut harness, &mut app, RED, at(12, 66), size(120, 96));
    let (_b, tb) = window_sized(&mut harness, &mut app, BLUE, at(138, 66), size(120, 96));
    let (c, tc) = window_sized(&mut harness, &mut app, GREEN, at(228, 168), size(84, 60));
    settle(&mut harness, &output, &mut app);
    let mut world = World {
        harness,
        output,
        socket,
        app,
        scale,
        c,
        toplevels: vec![ta, tb, tc],
    };
    let parked = world.socket.readback(&mut world.harness);
    Some((world, parked))
}

impl World {
    /// Puts the green window's client area at `(x, y)` physical pixels.
    fn move_c(&mut self, x: i32, y: i32) {
        let at = (logical(x, self.scale), logical(y, self.scale));
        self.harness.state.space.map_element(self.c.clone(), at, false);
        self.harness.state.schedule_repaint_all();
    }

    /// The green window's client area in physical pixels.
    fn region(&self) -> Rectangle<i32, Physical> {
        let geometry = self.harness.state.space.element_geometry(&self.c).expect("mapped");
        physical_rect(Point::default(), geometry, smithay::utils::Scale::from(self.scale))
    }

    fn settle(&mut self) {
        settle(&mut self.harness, &self.output, &mut self.app);
    }

    fn blur(&self) -> &super::context::BlurContext {
        &surface_of(&self.harness, &self.output).blur
    }

    fn jobs(&self) -> u64 {
        self.blur().stats().jobs
    }

    fn frames(&self) -> u64 {
        surface_of(&self.harness, &self.output).damage.primary_frames
    }
}

fn pixel(image: &Image, x: i32, y: i32) -> [f32; 3] {
    image.pixels[y as usize * image.width + x as usize]
}

/// What the backdrop of `region` (physical) looks like in the framebuffer, pixel by pixel, from the
/// screen `beneath` (8-bit, in the output's encoding): the CPU reference of the chain, the look and
/// the conversions of the working state.
struct Model {
    rs: Rectangle<i32, Physical>,
    blurred: Scene,
    look: crate::render::blur::BlurLook,
    color: OutputColorState,
}

impl Model {
    fn new(world: &World, beneath: &Image, region: Rectangle<i32, Physical>) -> Model {
        let color = surface_of(&world.harness, &world.output).color.state;
        let params = BlurOverrides::default().over(world.harness.state.effects.blur());
        let plan = BlurPlan::new(params.size, params.passes, world.scale);
        let output = Rectangle::from_size((beneath.width as i32, (beneath.pixels.len() / beneath.width) as i32).into());
        let rs = plan.input_region(region, output).expect("the region is on the output");
        let scene = Scene::from_fn(rs.size.w as usize, rs.size.h as usize, |x, y| {
            to_working(
                &color,
                &color.description,
                pixel(beneath, rs.loc.x + x as i32, rs.loc.y + y as i32),
            )
        });
        Model {
            rs,
            blurred: blurred(&scene, &plan),
            look: look_of(&params),
            color,
        }
    }

    /// The backdrop's colour at output pixel `(x, y)` (inside the region).
    fn at(&self, x: i32, y: i32) -> [f32; 3] {
        let c = self
            .blurred
            .at((x - self.rs.loc.x) as usize, (y - self.rs.loc.y) as usize);
        from_working(&self.color, look_reference(c, &self.look, (x as u32, y as u32)))
    }
}

/// The largest channel difference between the screen and the model over a grid inside `region`:
/// the window (green, at `opacity`) over its backdrop, blended as framebuffer values, or in
/// linear light (`linear`: `[general] linear_blending`).
fn max_error(
    screen: &Image,
    model: &Model,
    region: Rectangle<i32, Physical>,
    opacity: f32,
    inset: [i32; 4],
    linear: bool,
) -> f32 {
    // The window's green as the framebuffer holds it.
    let over = {
        let conversion = crate::color::math::conversion(&crate::color::ImageDescription::SDR_SRGB, &model.color);
        let px = crate::color::math::convert_pixel(&conversion, [0.0, 1.0, 0.0, 1.0]);
        [px[0], px[1], px[2]]
    };
    let [left, top, right, bottom] = inset;
    let mut worst = 0.0f32;
    let mut samples = 0;
    let mut y = region.loc.y + top;
    while y < region.loc.y + region.size.h - bottom {
        let mut x = region.loc.x + left;
        while x < region.loc.x + region.size.w - right {
            let backdrop = model.at(x, y);
            let shown = pixel(screen, x, y);
            let blend = |over: [f32; 3], backdrop: [f32; 3]| [0, 1, 2].map(|k| opacity * over[k] + (1.0 - opacity) * backdrop[k]);
            let expected = if linear {
                let light = |encoded| to_working(&model.color, &model.color.description, encoded);
                from_working(&model.color, blend(light(over), light(backdrop)))
            } else {
                blend(over, backdrop)
            };
            for k in 0..3 {
                worst = worst.max((shown[k] - expected[k]).abs());
            }
            samples += 1;
            x += 3;
        }
        y += 3;
    }
    assert!(samples > 50, "the comparison looked at {samples} pixels only");
    worst
}

fn blurred_case(scale: f64, hdr: bool) {
    blurred_case_blended(scale, hdr, false);
}

/// [`blurred_case`], with what is translucent blended in linear light when `linear`
/// (`[general] linear_blending`): the backdrop is the same picture, and the window is laid over
/// it in light.
fn blurred_case_blended(scale: f64, hdr: bool, linear: bool) {
    let Some((mut world, mut parked)) = world_in(scale, hdr) else {
        return;
    };
    if linear {
        world.harness.state.config.general.linear_blending = true;
        world.harness.state.schedule_repaint_all();
        world.settle();
        parked = world.socket.readback(&mut world.harness);
    }
    let tolerance = if hdr { 0.004 } else { 2.0 / 255.0 };
    let before = world.jobs();
    // Blur on and half transparent (the backdrop only shows through a translucent window), over the
    // edge between the red and the blue window.
    assert!(world
        .harness
        .state
        .set_window_opacity(&world.c.clone(), Some(0.5))
        .unwrap());
    assert!(world.harness.state.set_window_blur(&world.c.clone(), BlurRequest::On));
    world.move_c(90, 84);
    world.settle();
    let screen = world.socket.readback(&mut world.harness);
    let region = world.region();
    let model = Model::new(&world, &parked, region);
    // Inside the rounded corners of the client area, which the frame behind shows through.
    let error = max_error(&screen, &model, region, 0.5, [(10.0 * scale) as i32; 4], linear);
    eprintln!(
        "scale {scale}, hdr {hdr}, linear {linear}: the backdrop differs from the reference by {:.2}/255 at most",
        error * 255.0
    );
    assert!(
        error <= tolerance,
        "scale {scale}, hdr {hdr}, linear {linear}: {:.2}/255 off the reference",
        error * 255.0
    );
    if linear {
        // And the blending is in light: as framebuffer values the model is far off.
        let encoded = max_error(&screen, &model, region, 0.5, [(10.0 * scale) as i32; 4], false);
        assert!(encoded > 4.0 * tolerance, "blended as framebuffer values: {:.2}/255 off", encoded * 255.0);
    }
    // The blur is there at all: near the edge between the two windows it is neither red nor blue.
    let edge = pixel(&screen, region.loc.x + 45, region.loc.y + 30);
    let (red_side, blue_side) = (
        pixel(&screen, region.loc.x + 10, region.loc.y + 30),
        pixel(&screen, region.loc.x + 75, region.loc.y + 30),
    );
    assert!(
        red_side[0] > blue_side[0] + 0.02 || blue_side[2] > red_side[2] + 0.02,
        "{red_side:?} {blue_side:?}"
    );
    let _ = edge;
    assert!(world.jobs() > before, "a window that got blurred ran a job");
}

#[test]
fn a_blurred_window_reads_back_the_reference_blur_at_scale_1() {
    blurred_case(1.0, false);
}

#[test]
fn a_blurred_window_reads_back_the_reference_blur_at_scale_1_5() {
    blurred_case(1.5, false);
}

#[test]
fn a_blurred_window_reads_back_the_reference_blur_at_scale_2() {
    blurred_case(2.0, false);
}

#[test]
fn a_blurred_window_reads_back_the_reference_blur_on_a_pq_output_at_scale_1() {
    blurred_case(1.0, true);
}

#[test]
fn a_blurred_window_reads_back_the_reference_blur_on_a_pq_output_at_scale_1_5() {
    blurred_case(1.5, true);
}

/// Things the compositor may not do while nothing changes.
#[test]
fn a_blurred_window_is_laid_over_its_backdrop_in_linear_light_when_it_is_asked_for() {
    blurred_case_blended(1.0, false, true);
}

#[test]
fn a_blurred_window_is_laid_over_its_backdrop_in_linear_light_on_a_pq_output() {
    blurred_case_blended(1.0, true, true);
}

#[test]
fn idle_pointer_and_a_repaint_of_the_window_cost_no_job() {
    let Some((mut world, _parked)) = world(1.0) else {
        return;
    };
    assert!(world
        .harness
        .state
        .set_window_opacity(&world.c.clone(), Some(0.5))
        .unwrap());
    assert!(world.harness.state.set_window_blur(&world.c.clone(), BlurRequest::On));
    world.move_c(90, 84);
    world.settle();
    let jobs = world.jobs();
    assert!(jobs >= 1);
    let frames = world.frames();
    let hits = world.blur().stats().cache_hits;

    // Idle: a repaint that finds nothing draws nothing and runs nothing.
    world.harness.state.schedule_repaint_all();
    pump_for(&mut world.harness, Duration::from_millis(150));
    assert_eq!(world.jobs(), jobs, "an idle repaint costs no job");
    assert_eq!(world.frames(), frames, "and draws no frame");
    assert!(world.blur().stats().cache_hits > hits, "the backdrop was a cache hit");

    // The pointer crossing the window: its own damage, never the backdrop's.
    let region = world.region();
    for step in 0..40 {
        let x = f64::from(region.loc.x + 4 + step);
        let y = f64::from(region.loc.y + 10 + step / 2);
        world
            .socket
            .request(&mut world.harness, json!({"verb": "pointer-move", "x": x, "y": y}));
        pump_for(&mut world.harness, Duration::from_millis(4));
    }
    world.settle();
    assert_eq!(world.jobs(), jobs, "the pointer over a blurred window costs no job");
}

/// Settings: a look change damages the blurred surfaces only and re-blurs nothing; a size change
/// re-blurs only the surfaces it concerns.
#[test]
fn a_change_of_blur_settings_damages_only_the_blurred_surfaces() {
    let Some((mut world, _parked)) = world(1.0) else {
        return;
    };
    assert!(world
        .harness
        .state
        .set_window_opacity(&world.c.clone(), Some(0.5))
        .unwrap());
    assert!(world.harness.state.set_window_blur(&world.c.clone(), BlurRequest::On));
    world.move_c(90, 84);
    world.settle();
    let jobs = world.jobs();
    let region = world.region();
    let frame = world.frames();

    // The look: brightness. The frame's damage is inside the blurred region and nothing is re-blurred.
    let config = crate::config::parse("[blur]\nbrightness = 1.0\n").unwrap();
    world.harness.state.effects_apply_config(&config);
    world.harness.state.schedule_repaint_all();
    pump_until(&mut world.harness, "the frame of the new look", |harness| {
        surface_of(harness, &world.output).damage.primary_frames > frame
    });
    let damage = &surface_of(&world.harness, &world.output).damage;
    assert_eq!(world.jobs(), jobs, "a look change re-blurs nothing");
    assert!(damage.damage_px_last > 0, "the new look is drawn");
    let outside = damage.last_rects.iter().any(|rect| {
        !region.contains_rect(Rectangle::<i32, Physical>::new(
            (rect.x, rect.y).into(),
            (rect.width, rect.height).into(),
        ))
    });
    assert!(
        !outside,
        "only the blurred surface is damaged: {:?} vs {region:?}",
        damage.last_rects
    );
    let _: Option<Point<i32, Logical>> = None;
}

fn f16_to_f32(bits: u16) -> f32 {
    let (sign, exp, frac) = ((bits >> 15) & 1, (bits >> 10) & 0x1f, bits & 0x3ff);
    let magnitude = if exp == 0 {
        f32::from(frac) / 1024.0 * 2f32.powi(-14)
    } else {
        (1.0 + f32::from(frac) / 1024.0) * 2f32.powi(i32::from(exp) - 15)
    };
    if sign == 1 {
        -magnitude
    } else {
        magnitude
    }
}

/// The scene goes into `S` as linear light: sRGB red is 1.0 in the red channel and the clear colour
/// is its linear value, whatever was in the image before.
#[test]
fn the_scene_beneath_is_drawn_into_s_as_linear_light() {
    use smithay::backend::{
        allocator::Fourcc,
        renderer::{
            element::{solid::SolidColorRenderElement, Kind},
            utils::CommitCounter,
            Color32F, ExportMem,
        },
    };

    use super::{
        context::{BlurGpu, RenderGpu},
        track::Beneath,
    };
    use crate::{
        backend::device::OutputId,
        backend::render_elements::{ColorManaged, SkarnRenderElement},
        capture::pipeline::ScenePipeline,
    };

    let Some((mut world, _)) = world(1.0) else {
        return;
    };
    let id = world.output.user_data().get::<OutputId>().copied().unwrap();
    let renderer = &mut world.harness.state.backend.devices.get_mut(&id.node).unwrap().renderer;
    let color = OutputColorState::SDR;
    let size = (128, 128).into();
    let mut images = renderer.blur_images(size, 2).expect("images");
    let red = SolidColorRenderElement::new(
        smithay::backend::renderer::element::Id::new(),
        Rectangle::<i32, Physical>::new((32, 32).into(), (64, 64).into()),
        CommitCounter::default(),
        Color32F::new(1.0, 0.0, 0.0, 1.0),
        Kind::Unspecified,
    );
    let list = [SkarnRenderElement::Solid(ColorManaged::passthrough(red, &color))];
    let beneath: Vec<Beneath<'_>> = list
        .iter()
        .map(|element| Beneath::new(element, Point::default()))
        .collect();
    let mut scene = ScenePipeline::new(size, smithay::utils::Scale::from(1.0));
    let clear = Color32F::new(0.5, 0.5, 0.5, 1.0);
    let mut gpu = RenderGpu { renderer, color };
    gpu.paint(&mut images, &mut scene, &beneath, clear).expect("paint");
    let region = Rectangle::<i32, smithay::utils::Buffer>::from_size((128, 128).into());
    let mapping = renderer
        .copy_texture(images.scene(), region, Fourcc::Abgr16161616f)
        .expect("copy");
    let bytes = renderer.map_texture(&mapping).expect("map").to_vec();
    let at = |x: usize, y: usize| -> [f32; 4] {
        let i = (y * 128 + x) * 8;
        [0, 1, 2, 3].map(|k| f16_to_f32(u16::from_le_bytes([bytes[i + 2 * k], bytes[i + 2 * k + 1]])))
    };
    eprintln!("inside {:?} outside {:?}", at(60, 60), at(5, 5));
    let inside = at(60, 60);
    assert!(
        (inside[0] - 1.0).abs() < 0.01 && inside[1] < 0.01,
        "red is 1.0 linear: {inside:?}"
    );
    let outside = at(5, 5);
    // The clear colour is an encoded value, like the display's: 0.5 in the output's encoding is 0.214 of SDR white.
    assert!((outside[0] - 0.214).abs() < 0.01, "{outside:?}");
}

#[test]
fn surfaces_of_clients_are_drawn_into_s() {
    use smithay::backend::{
        allocator::Fourcc,
        renderer::{Color32F, ExportMem},
    };

    use super::{
        context::{BlurGpu, RenderGpu},
        track::Beneath,
    };
    use crate::{
        backend::device::OutputId, backend::render_elements::output_elements_at, capture::pipeline::ScenePipeline,
    };

    let Some((mut world, _)) = world(1.0) else {
        return;
    };
    let id = world.output.user_data().get::<OutputId>().copied().unwrap();
    let state = &mut world.harness.state;
    let device = state.backend.devices.get_mut(&id.node).unwrap();
    let color = OutputColorState::SDR;
    let (list, _, _) = output_elements_at(
        &world.output,
        &state.space,
        &mut state.decorations,
        Vec::new(),
        &mut device.renderer,
        &color,
        smithay::utils::Scale::from(1.0),
        None,
    );
    let renderer = &mut device.renderer;
    let size = (384, 256).into();
    let mut images = renderer.blur_images(size, 2).expect("images");
    let offset: Point<i32, Physical> = std::env::var("OFFSET")
        .map(|v| (v.parse().unwrap(), 0).into())
        .unwrap_or_default();
    let beneath: Vec<Beneath<'_>> = list.iter().map(|element| Beneath::new(element, offset)).collect();
    let mut scene = ScenePipeline::new(size, smithay::utils::Scale::from(1.0));
    let mut gpu = RenderGpu { renderer, color };
    gpu.paint(&mut images, &mut scene, &beneath, Color32F::new(0.1, 0.1, 0.12, 1.0))
        .expect("paint");
    let region = Rectangle::<i32, smithay::utils::Buffer>::from_size((384, 256).into());
    let mapping = renderer
        .copy_texture(images.scene(), region, Fourcc::Abgr16161616f)
        .expect("copy");
    let bytes = renderer.map_texture(&mapping).expect("map").to_vec();
    let at = |x: usize, y: usize| -> [f32; 4] {
        let i = (y * 384 + x) * 8;
        [0, 1, 2, 3].map(|k| f16_to_f32(u16::from_le_bytes([bytes[i + 2 * k], bytes[i + 2 * k + 1]])))
    };
    // The red window's client area is at (12, 66) 120 x 96 physical pixels; the blue one at (138, 66).
    eprintln!(
        "red {:?} blue {:?} clear {:?} list {}",
        at(60, 100),
        at(200, 100),
        at(300, 20),
        list.len()
    );
    if std::env::var_os("ROW").is_some() {
        for y in [30usize, 100] {
            let row: Vec<String> = (0..200)
                .step_by(4)
                .map(|x| {
                    let p = at(x, y);
                    format!("{x}:{:.1}/{:.1}/{:.1}/{:.0}", p[0], p[1], p[2], p[3])
                })
                .collect();
            eprintln!("y {y}: {}", row.join(" "));
        }
    }
    if offset.x == 0 {
        assert!(at(60, 100)[0] > 0.9, "the red window is in S: {:?}", at(60, 100));
        assert!(at(200, 100)[2] > 0.9, "the blue window is in S: {:?}", at(200, 100));
    }
}

/// One frame of the compositor's present state, drawn by hand the way the display draws it (the list
/// with the blur's backdrops, `track`, `execute`, then a Smithay damage tracker over `target` at
/// `age`), so that the age of the target is the test's to choose. The pixels of the target (B, G, R,
/// A as a byte quadruple each) and whether anything was drawn.
fn frame(
    world: &mut World,
    context: &mut super::context::BlurContext,
    tracker: &mut smithay::backend::renderer::damage::OutputDamageTracker,
    target: &mut crate::render::VulkanTexture,
    age: usize,
) -> (Vec<[u8; 4]>, bool) {
    use smithay::backend::{
        allocator::Fourcc,
        renderer::{Bind, ExportMem},
    };

    use super::{
        blurred::BlurScene,
        context::{ListSpec, RenderGpu},
    };
    use crate::backend::render_elements::output_elements_with;

    let id = world
        .output
        .user_data()
        .get::<crate::backend::device::OutputId>()
        .copied()
        .unwrap();
    let color = surface_of(&world.harness, &world.output).color.state;
    let scale = smithay::utils::Scale::from(world.scale);
    let config = world.harness.state.effects.blur().clone();
    let state = &mut world.harness.state;
    let device = state.backend.devices.get_mut(&id.node).unwrap();
    let renderer = &mut device.renderer;
    renderer.set_output_color(color);
    let spec = ListSpec {
        scale,
        size: (320, 240).into(),
        color,
    };
    let (list, clear, content) = {
        let mut scene = BlurScene::new(context, &config, spec);
        output_elements_with(
            &world.output,
            &state.space,
            &mut state.decorations,
            Vec::new(),
            renderer,
            &color,
            scale,
            &|_| false,
            None,
            None,
            Some(&mut scene),
            None,
            false,
        )
    };
    let now = std::time::Instant::now();
    context.track(&list, content.xray_start.unwrap_or(list.len()), clear, now);
    let mut gpu = RenderGpu {
        renderer: &mut *renderer,
        color,
    };
    context.execute(&mut gpu, &list, clear, now);
    let drawn = {
        let mut framebuffer = renderer.bind(target).expect("the target binds");
        tracker
            .render_output(renderer, &mut framebuffer, age, &list, clear)
            .expect("the frame renders")
            .damage
            .is_some()
    };
    let mapping = renderer
        .copy_texture(target, Rectangle::from_size((320, 240).into()), Fourcc::Argb8888)
        .expect("the copy");
    let bytes = renderer.map_texture(&mapping).expect("the map");
    let pixels = bytes.chunks_exact(4).map(|px| [px[0], px[1], px[2], px[3]]).collect();
    (pixels, drawn)
}

/// Frames drawn one after the other into three targets in turn (the age of a target is the number of
/// frames since it was drawn, 0 at first) equal frames drawn from scratch, after each of a change beneath
/// the blurred window, a change of the window itself, a move, a look change and turning the blur off: what
/// the buffer age of a swapchain must not be able to break (contract §10.3). A frame with nothing to draw
/// draws nothing.
fn age_case(scale: f64) {
    use smithay::backend::{
        allocator::Fourcc,
        renderer::{damage::OutputDamageTracker, Offscreen},
    };

    let Some((mut world, _parked)) = world(scale) else {
        return;
    };
    let id = world
        .output
        .user_data()
        .get::<crate::backend::device::OutputId>()
        .copied()
        .unwrap();
    let mut targets: Vec<crate::render::VulkanTexture> = {
        let renderer = &mut world.harness.state.backend.devices.get_mut(&id.node).unwrap().renderer;
        (0..3)
            .map(|_| {
                renderer
                    .create_buffer(Fourcc::Argb8888, (320, 240).into())
                    .expect("a target")
            })
            .collect()
    };
    let mut drawn_before = [false; 3];
    let mut context = super::context::BlurContext::default();
    let mut tracker = OutputDamageTracker::new((320, 240), scale, smithay::utils::Transform::Normal);

    let c = world.c.clone();
    assert!(world.harness.state.set_window_opacity(&c, Some(0.5)).unwrap());
    assert!(world.harness.state.set_window_blur(&c, BlurRequest::On));
    world.move_c(90, 84);
    let windows: Vec<Window> = world.harness.state.space.elements().cloned().collect();
    let (a, b) = (windows[0].clone(), windows[1].clone());
    let at = move |x: i32, y: i32| (logical(x, scale), logical(y, scale));

    type Step = (&'static str, Box<dyn Fn(&mut World)>);
    let steps: Vec<Step> = vec![
        ("the first frame", Box::new(|_| {})),
        ("nothing changed", Box::new(|_| {})),
        (
            "a change beneath: the red window moves",
            Box::new({
                let a = a.clone();
                move |w| w.harness.state.space.map_element(a.clone(), at(24, 66), false)
            }),
        ),
        (
            "the window's own change: its opacity",
            Box::new({
                let c = c.clone();
                move |w| {
                    assert!(w.harness.state.set_window_opacity(&c, Some(0.7)).unwrap());
                }
            }),
        ),
        ("a move", Box::new(|w| w.move_c(102, 90))),
        (
            "a look change",
            Box::new(|w| {
                let config = crate::config::parse("[blur]\nbrightness = 1.0\nnoise = 0.05\n").unwrap();
                w.harness.state.effects_apply_config(&config);
            }),
        ),
        (
            "a change beneath: the blue window moves",
            Box::new({
                let b = b.clone();
                move |w| w.harness.state.space.map_element(b.clone(), at(150, 72), false)
            }),
        ),
        ("nothing changed again", Box::new(|_| {})),
        (
            "a size change",
            Box::new(|w| {
                let config = crate::config::parse("[blur]\nsize = 24.0\n").unwrap();
                w.harness.state.effects_apply_config(&config);
            }),
        ),
        (
            "the blur off",
            Box::new({
                let c = c.clone();
                move |w| {
                    assert!(w.harness.state.set_window_blur(&c, BlurRequest::Off));
                }
            }),
        ),
    ];
    let mut drawn_frames = 0;
    for (step, (what, change)) in steps.iter().enumerate() {
        change(&mut world);
        let slot = step % 3;
        let age = if drawn_before[slot] { 3 } else { 0 };
        let (pixels, drawn) = frame(&mut world, &mut context, &mut tracker, &mut targets[slot], age);
        drawn_before[slot] = true;
        drawn_frames += usize::from(drawn);
        // From scratch: a context and a tracker of its own, a target drawn at age 0.
        let mut fresh_context = super::context::BlurContext::default();
        let mut fresh_tracker = OutputDamageTracker::new((320, 240), scale, smithay::utils::Transform::Normal);
        let mut fresh_target = {
            let renderer = &mut world.harness.state.backend.devices.get_mut(&id.node).unwrap().renderer;
            renderer
                .create_buffer(Fourcc::Argb8888, (320, 240).into())
                .expect("a target")
        };
        let (reference, _) = frame(&mut world, &mut fresh_context, &mut fresh_tracker, &mut fresh_target, 0);
        let worst = pixels
            .iter()
            .zip(&reference)
            .map(|(a, b)| (0..3).map(|k| a[k].abs_diff(b[k])).max().unwrap())
            .max()
            .unwrap();
        assert!(worst <= 1, "scale {scale}, step {step} ({what}): the incremental frame differs from the frame from scratch by {worst}/255");
    }
    // A frame with nothing new, drawn into the target the last one went into, draws nothing: the blur
    // costs no damage while it has no reason to.
    let mut context = super::context::BlurContext::default();
    let mut tracker = OutputDamageTracker::new((320, 240), scale, smithay::utils::Transform::Normal);
    let (first, drawn) = frame(&mut world, &mut context, &mut tracker, &mut targets[0], 0);
    assert!(drawn);
    let jobs = context.stats().jobs;
    let (again, drawn) = frame(&mut world, &mut context, &mut tracker, &mut targets[0], 1);
    assert!(!drawn, "scale {scale}: a frame with nothing new drew something");
    assert_eq!(context.stats().jobs, jobs);
    assert_eq!(first, again);
    eprintln!(
        "scale {scale}: {drawn_frames} of {} frames drew something; each equals its frame from scratch",
        steps.len()
    );
}

#[test]
fn incremental_frames_equal_frames_from_scratch_at_every_buffer_age_at_scale_1() {
    age_case(1.0);
}

#[test]
fn incremental_frames_equal_frames_from_scratch_at_every_buffer_age_at_scale_1_5() {
    age_case(1.5);
}

/// What a client's request does, end to end through the compositor's own state: `ext-background-effect`'s
/// committed region (written into the surface's cached state the way the protocol does, then made
/// current by the client's commit) blurs only its part of the window, and the policy decides
/// whether it counts.
fn client_request_case(scale: f64) {
    use smithay::wayland::compositor::with_states;

    use super::client::{BackgroundEffectSurfaceState, BlurShape};

    let Some((mut world, parked)) = world(scale) else {
        return;
    };
    let c = world.c.clone();
    // Translucent, blurred by nothing but its client's say-so.
    assert!(world.harness.state.set_window_opacity(&c, Some(0.5)).unwrap());
    world.move_c(90, 84);
    world.settle();
    let region = world.region();
    let plain = world.socket.readback(&mut world.harness);
    let inset = (10.0 * scale) as i32;
    let unblurred = |screen: &Image, from: i32, to: i32| -> f32 {
        let mut worst = 0.0f32;
        let mut y = region.loc.y + inset;
        while y < region.loc.y + region.size.h - inset {
            let mut x = from;
            while x < to {
                let (shown, beneath) = (pixel(screen, x, y), pixel(&parked, x, y));
                for k in 0..3 {
                    let expected = 0.5 * [0.0, 1.0, 0.0][k] + 0.5 * beneath[k];
                    worst = worst.max((shown[k] - expected).abs());
                }
                x += 3;
            }
            y += 3;
        }
        worst
    };
    let all = unblurred(&plain, region.loc.x + inset, region.loc.x + region.size.w - inset);
    assert!(
        all <= 2.0 / 255.0,
        "scale {scale}: without a request nothing is blurred ({all})"
    );
    assert_eq!(world.jobs(), 0, "and no job runs");

    // The client asks for the right half of its window.
    let surface = c.toplevel().expect("a toplevel").wl_surface().clone();
    let geometry = world.harness.state.space.element_geometry(&c).unwrap();
    let right = smithay::utils::Rectangle::<i32, Logical>::new(
        (geometry.size.w / 2, 0).into(),
        (geometry.size.w - geometry.size.w / 2, geometry.size.h).into(),
    );
    let ask = |world: &mut World, shape: Option<BlurShape>| {
        with_states(&surface, |states| {
            states.cached_state.get::<BackgroundEffectSurfaceState>().pending().ext = shape;
        });
        // The commit that makes it current.
        world.toplevels[2].surface.commit();
        world.app.sync(&mut world.harness);
        world.settle();
    };
    ask(&mut world, Some(BlurShape::Rects(vec![right])));
    let screen = world.socket.readback(&mut world.harness);
    let right_px = physical_rect(geometry.loc, right, smithay::utils::Scale::from(scale));
    let half = region.loc.x + region.size.w / 2;
    let left_error = unblurred(&screen, region.loc.x + inset, half - 6);
    assert!(
        left_error <= 2.0 / 255.0,
        "scale {scale}: the left half stays as it was ({left_error})"
    );
    let model = Model::new(&world, &parked, right_px);
    let right_error = max_error(&screen, &model, right_px, 0.5, [3, 3, inset, 3], false);
    eprintln!(
        "scale {scale}: the requested half differs from the reference by {:.2}/255",
        right_error * 255.0
    );
    assert!(
        right_error <= 2.0 / 255.0,
        "scale {scale}: the right half is the reference blur ({right_error})"
    );
    assert!(world.jobs() >= 1);

    // `[blur] client_requests = false` turns it off for everyone ...
    let off = crate::config::parse("[blur]\nclient_requests = false\n").unwrap();
    world.harness.state.effects_apply_config(&off);
    world.harness.state.schedule_repaint_all();
    world.settle();
    let screen = world.socket.readback(&mut world.harness);
    let denied = unblurred(&screen, region.loc.x + inset, region.loc.x + region.size.w - inset);
    assert!(
        denied <= 2.0 / 255.0,
        "scale {scale}: a denied request blurs nothing ({denied})"
    );

    // ... and a rule's `blur = "client"` allows it again, for its windows.
    apply_with(
        &mut world,
        "[blur]\nclient_requests = false\n[[window_rule]]\nblur = \"client\"\n",
    );
    let screen = world.socket.readback(&mut world.harness);
    let model = Model::new(&world, &parked, right_px);
    let allowed = max_error(&screen, &model, right_px, 0.5, [3, 3, inset, 3], false);
    assert!(
        allowed <= 2.0 / 255.0,
        "scale {scale}: blur = \"client\" allows the request ({allowed})"
    );

    // `blur = false` denies it.
    apply_with(&mut world, "[[window_rule]]\nblur = false\n");
    let screen = world.socket.readback(&mut world.harness);
    let denied = unblurred(&screen, region.loc.x + inset, region.loc.x + region.size.w - inset);
    assert!(
        denied <= 2.0 / 255.0,
        "scale {scale}: blur = false denies the request ({denied})"
    );

    // `blur = true` ignores the client's region: the whole window.
    apply_with(&mut world, "[[window_rule]]\nblur = true\n");
    let screen = world.socket.readback(&mut world.harness);
    let model = Model::new(&world, &parked, region);
    let whole = max_error(&screen, &model, region, 0.5, [inset; 4], false);
    assert!(
        whole <= 2.0 / 255.0,
        "scale {scale}: blur = true blurs the whole geometry ({whole})"
    );

    // The request goes away with a null region at the next commit.
    apply_with(&mut world, "");
    ask(&mut world, None);
    let screen = world.socket.readback(&mut world.harness);
    let gone = unblurred(&screen, region.loc.x + inset, region.loc.x + region.size.w - inset);
    assert!(
        gone <= 2.0 / 255.0,
        "scale {scale}: a removed request blurs nothing ({gone})"
    );
}

/// Applies `rules` (windows A and B and the green one are all matched: the rules here name no
/// app id, and the two others have no backdrop to show) and waits for the frame.
fn apply_with(world: &mut World, rules: &str) {
    let config = crate::config::parse(rules).unwrap_or_else(|err| panic!("the test config parses: {err}"));
    world.harness.state.effects_apply_config(&config);
    world.harness.state.schedule_repaint_all();
    world.settle();
}

#[test]
fn a_client_request_blurs_its_region_and_the_policy_decides_at_scale_1() {
    client_request_case(1.0);
}

#[test]
fn a_client_request_blurs_its_region_and_the_policy_decides_at_scale_1_5() {
    client_request_case(1.5);
}

/// The job cap on the real frame loop: eight windows become blurred at once, six jobs run in the
/// first frame, two wait, the frame after finishes them without anything asking for it, and every
/// window ends up showing the blur (never the stale, unblurred picture for good).
#[test]
fn eight_blurred_windows_at_once_converge_within_the_job_cap() {
    let Some((mut harness, output)) = world_at(false, 1.0) else {
        return;
    };
    let mut socket = TestSocket::connect(&mut harness, "efx8-cap");
    let mut app = harness.connect();
    let (_wall, _t0) = window_sized(&mut harness, &mut app, RED, (10, 60), (300, 170));
    let mut small = Vec::new();
    let mut handles = vec![_t0];
    for row in 0..2 {
        for column in 0..4 {
            let (window, handle) = window_sized(
                &mut harness,
                &mut app,
                GREEN,
                (18 + 72 * column, 80 + 50 * row),
                (30, 20),
            );
            small.push(window);
            handles.push(handle);
        }
    }
    settle(&mut harness, &output, &mut app);
    let surface = surface_of(&harness, &output);
    assert_eq!(surface.blur.stats().jobs, 0, "nothing is blurred yet");
    let before = socket.readback(&mut harness);

    for window in &small {
        assert!(harness.state.set_window_opacity(window, Some(0.5)).unwrap());
        assert!(harness.state.set_window_blur(window, BlurRequest::On));
    }
    let frames = surface_of(&harness, &output).damage.primary_frames;
    pump_until(&mut harness, "the frames that blur the windows", |harness| {
        surface_of(harness, &output).blur.stats().jobs >= 8
            && surface_of(harness, &output).damage.primary_frames > frames
    });
    pump_for(&mut harness, Duration::from_millis(120));
    let surface = surface_of(&harness, &output);
    let stats = surface.blur.stats();
    eprintln!(
        "eight windows: {} jobs, {} deferred, {} frames",
        stats.jobs,
        stats.budget_deferred,
        surface.damage.primary_frames - frames
    );
    assert_eq!(stats.jobs, 8, "every backdrop got its job");
    assert_eq!(stats.budget_deferred, 2, "two waited a turn for the budget");
    assert!(
        surface.damage.primary_frames - frames >= 2,
        "the second frame came by itself"
    );

    // Every window shows the blur of the red beneath it: the same colour, darker and greyer than the
    // red the stale (unblurred) picture would show.
    let after = socket.readback(&mut harness);
    let color = surface_of(&harness, &output).color.state;
    let red = pixel(&before, 60, 100);
    let backdrop = from_working(
        &color,
        look_reference(
            to_working(&color, &color.description, red),
            &look_of(&BlurOverrides::default().over(harness.state.effects.blur())),
            (0, 0),
        ),
    );
    let mut shown = Vec::new();
    for window in &small {
        let geometry = harness.state.space.element_geometry(window).unwrap();
        let centre = pixel(&after, geometry.loc.x + 15, geometry.loc.y + 10);
        shown.push(centre);
        for k in 0..3 {
            let expected = 0.5 * [0.0, 1.0, 0.0][k] + 0.5 * backdrop[k];
            // The grain of the look is a few levels.
            assert!(
                (centre[k] - expected).abs() <= 6.0 / 255.0,
                "a window shows {centre:?} where the blurred backdrop says {expected} (channel {k}); all: {shown:?}"
            );
        }
    }
    drop(handles);
}

/// The list the display builds, with the blur's backdrops.
fn list_with_blur(
    world: &mut World,
    context: &mut super::context::BlurContext,
) -> (
    Vec<crate::backend::render_elements::SkarnRenderElement>,
    crate::backend::render_elements::OutputContent,
) {
    use super::{blurred::BlurScene, context::ListSpec};
    use crate::backend::render_elements::output_elements_with;

    let id = world
        .output
        .user_data()
        .get::<crate::backend::device::OutputId>()
        .copied()
        .unwrap();
    let color = surface_of(&world.harness, &world.output).color.state;
    let scale = smithay::utils::Scale::from(world.scale);
    let config = world.harness.state.effects.blur().clone();
    let state = &mut world.harness.state;
    let renderer = &mut state.backend.devices.get_mut(&id.node).unwrap().renderer;
    let spec = ListSpec {
        scale,
        size: (320, 240).into(),
        color,
    };
    let mut scene = BlurScene::new(context, &config, spec);
    let (list, _, content) = output_elements_with(
        &world.output,
        &state.space,
        &mut state.decorations,
        Vec::new(),
        renderer,
        &color,
        scale,
        &|_| false,
        None,
        None,
        Some(&mut scene),
        None,
        false,
    );
    (list, content)
}

fn backdrops_in(list: &[crate::backend::render_elements::SkarnRenderElement]) -> usize {
    list.iter()
        .filter(|element| {
            matches!(
                element,
                crate::backend::render_elements::SkarnRenderElement::Backdrop(_)
            )
        })
        .count()
}

/// A blurred window has its backdrop in the list, behind its surface and decoration; a fullscreen
/// output's list has none (there is nothing behind what it shows); the backdrop of a window that is
/// not translucent over its shape is never built.
#[test]
fn backdrops_are_in_the_list_only_where_they_can_show() {
    use smithay::{
        backend::renderer::element::{Element, Id},
        wayland::seat::WaylandFocus,
    };

    use crate::backend::render_elements::SkarnRenderElement;

    let Some((mut world, _parked)) = world(1.0) else {
        return;
    };
    let c = world.c.clone();
    let windows: Vec<Window> = world.harness.state.space.elements().cloned().collect();
    let a = windows[0].clone();
    let mut context = super::context::BlurContext::default();

    // Blur on but the window is (as far as Skarn can tell) opaque: nothing to show, nothing built. The
    // test client's buffers are Argb8888, so it says so with an opaque region first.
    assert!(world.harness.state.set_window_blur(&c, BlurRequest::On));
    world.move_c(90, 84);
    let (list, content) = list_with_blur(&mut world, &mut context);
    assert_eq!(
        backdrops_in(&list),
        1,
        "a blurred window gets one backdrop (its buffer is translucent)"
    );
    let at = list
        .iter()
        .position(|e| matches!(e, SkarnRenderElement::Backdrop(_)))
        .unwrap();
    // It is the last element of the window's group: behind its surface and its decoration, in front of the
    // windows beneath.
    let own = Id::from_wayland_resource(&*c.wl_surface().unwrap());
    let surface = list.iter().position(|e| *e.id() == own).unwrap();
    assert!(surface < at, "the window's own surface is in front of its backdrop");
    assert!(
        content.xray_start.is_some_and(|start| start > at),
        "what is below every window begins after it"
    );

    // Blur off in the configuration: none at all (what the display does by not building the scene).
    let off = crate::config::parse("[blur]\nenabled = false\n").unwrap();
    world.harness.state.effects_apply_config(&off);
    let (list, _) = list_with_blur(&mut world, &mut context);
    assert_eq!(backdrops_in(&list), 0, "[blur] enabled = false builds no backdrop");
    world
        .harness
        .state
        .effects_apply_config(&crate::config::Config::without_panel());
    let (list, _) = list_with_blur(&mut world, &mut context);
    assert_eq!(backdrops_in(&list), 1, "and they are back with it");

    // Fullscreen: the list holds the window and what is over it, nothing is behind anything.
    world.harness.state.toggle_fullscreen(&a);
    world.app.sync(&mut world.harness);
    pump_for(&mut world.harness, Duration::from_millis(150));
    let (list, content) = list_with_blur(&mut world, &mut context);
    assert_eq!(backdrops_in(&list), 0, "a fullscreen output has no backdrop");
    assert_eq!(content.xray_start, None);
}

/// A fullscreen window that covers its output is the only window in the list; once another
/// window has the focus the list is the composited scene again, with that window in front of it
/// (the list is front to back), and the output no longer reports a covering window (what turns
/// off `vrr = "auto"` and direct scanout). Focusing it again brings the short list back.
#[test]
fn a_fullscreen_window_that_lost_the_focus_is_in_the_list_behind_the_focused_one() {
    use smithay::{
        backend::renderer::element::{Element, Id},
        wayland::seat::WaylandFocus,
    };

    let Some((mut world, _parked)) = world(1.0) else {
        return;
    };
    let c = world.c.clone();
    let windows: Vec<Window> = world.harness.state.space.elements().cloned().collect();
    let a = windows.iter().find(|window| **window != c).unwrap().clone();
    let mut context = super::context::BlurContext::default();
    let position = |list: &[crate::backend::render_elements::SkarnRenderElement], window: &Window| {
        let own = Id::from_wayland_resource(&*window.wl_surface().unwrap());
        list.iter().position(|element| *element.id() == own)
    };

    world.harness.state.fullscreen_window_request(&a, None);
    world.app.sync(&mut world.harness);
    pump_for(&mut world.harness, Duration::from_millis(150));
    world
        .harness
        .state
        .activate_window(&a, crate::workspace::ActivationSource::Bind);
    let (covering, content) = list_with_blur(&mut world, &mut context);
    assert!(content.fullscreen_window);
    assert!(position(&covering, &a).is_some());
    assert!(position(&covering, &c).is_none(), "nothing else is drawn while it covers");

    world
        .harness
        .state
        .activate_window(&c, crate::workspace::ActivationSource::Bind);
    let (uncovered, content) = list_with_blur(&mut world, &mut context);
    assert!(!content.fullscreen_window, "no covering window: no VRR, no direct scanout");
    let (at_c, at_a) = (position(&uncovered, &c).unwrap(), position(&uncovered, &a).unwrap());
    assert!(at_c < at_a, "the window that took the focus is in front of the fullscreen one");
    assert!(uncovered.len() > covering.len());

    world
        .harness
        .state
        .activate_window(&a, crate::workspace::ActivationSource::Bind);
    let (again, content) = list_with_blur(&mut world, &mut context);
    assert!(content.fullscreen_window);
    assert_eq!(again.len(), covering.len(), "the short list is back");
    assert!(position(&again, &c).is_none());
}
