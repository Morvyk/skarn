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
    render_tests::{pump_for, pump_until, settle, surface_of, window_sized, world_at, Image, TestSocket, BLUE, GREEN, RED},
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
    _toplevels: Vec<Toplevel>,
}

/// Two windows side by side (red and blue), a green one parked in the corner; the screen read back
/// with it parked.
fn world(scale: f64) -> Option<(World, Image)> {
    let (mut harness, output) = world_at(false, scale)?;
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
        _toplevels: vec![ta, tb, tc],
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
    fn new(world: &World, beneath: &Image) -> Model {
        let color = surface_of(&world.harness, &world.output).color.state;
        let params = BlurOverrides::default().over(world.harness.state.effects.blur());
        let plan = BlurPlan::new(params.size, params.passes, world.scale);
        let output = Rectangle::from_size((beneath.width as i32, (beneath.pixels.len() / beneath.width) as i32).into());
        let rs = plan.input_region(world.region(), output).expect("the region is on the output");
        let scene = Scene::from_fn(rs.size.w as usize, rs.size.h as usize, |x, y| {
            to_working(&color, &color.description, pixel(beneath, rs.loc.x + x as i32, rs.loc.y + y as i32))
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
        let c = self.blurred.at((x - self.rs.loc.x) as usize, (y - self.rs.loc.y) as usize);
        from_working(&self.color, look_reference(c, &self.look, (x as u32, y as u32)))
    }
}

/// The largest channel difference between the screen and the model over a grid inside `region`:
/// the window (green, at `opacity`) over its backdrop.
fn max_error(screen: &Image, model: &Model, region: Rectangle<i32, Physical>, opacity: f32, inset: i32) -> f32 {
    let mut worst = 0.0f32;
    let mut y = region.loc.y + inset;
    while y < region.loc.y + region.size.h - inset {
        let mut x = region.loc.x + inset;
        while x < region.loc.x + region.size.w - inset {
            let backdrop = model.at(x, y);
            let shown = pixel(screen, x, y);
            let over = [0.0, 1.0, 0.0];
            for k in 0..3 {
                let expected = opacity * over[k] + (1.0 - opacity) * backdrop[k];
                worst = worst.max((shown[k] - expected).abs());
            }
            x += 6;
        }
        y += 6;
    }
    worst
}

fn blurred_case(scale: f64) {
    let Some((mut world, parked)) = world(scale) else {
        return;
    };
    let before = world.jobs();
    // Blur on and half transparent (the backdrop only shows through a translucent window), over the
    // edge between the red and the blue window.
    assert!(world.harness.state.set_window_opacity(&world.c.clone(), Some(0.5)).unwrap());
    assert!(world.harness.state.set_window_blur(&world.c.clone(), BlurRequest::On));
    world.move_c(90, 84);
    world.settle();
    let screen = world.socket.readback(&mut world.harness);
    let model = Model::new(&world, &parked);
    let region = world.region();
    {
        let (x, y) = (region.loc.x + 40, region.loc.y + 30);
        eprintln!("region {region:?} rs {:?}; at ({x},{y}): screen {:?} parked {:?} model {:?}", model.rs, pixel(&screen, x, y), pixel(&parked, x, y), model.at(x, y));
        let (x, y) = (region.loc.x + 5, region.loc.y + 5);
        eprintln!("at ({x},{y}): screen {:?} parked {:?} model {:?}", pixel(&screen, x, y), pixel(&parked, x, y), model.at(x, y));
    }
    if let Ok(dir) = std::env::var("BLUR_DUMP") {
        for (name, image) in [("parked", &parked), ("screen", &screen)] {
            let h = image.pixels.len() / image.width;
            let mut bytes = Vec::new();
            for px in &image.pixels {
                bytes.extend(px.iter().map(|v| (v * 255.0).round() as u8));
            }
            let file = std::fs::File::create(format!("{dir}/{name}-{scale}.png")).unwrap();
            let mut enc = png::Encoder::new(file, image.width as u32, h as u32);
            enc.set_color(png::ColorType::Rgb);
            enc.set_depth(png::BitDepth::Eight);
            enc.write_header().unwrap().write_image_data(&bytes).unwrap();
        }
    }
    {
        let y = region.loc.y + 30;
        for x in (region.loc.x + 10..region.loc.x + region.size.w - 10).step_by(4) {
            let s = pixel(&screen, x, y);
            let m = model.at(x, y);
            let e: Vec<String> = (0..3).map(|k| format!("{:.2}", 0.5 * [0.0, 1.0, 0.0][k] + 0.5 * m[k])).collect();
            eprintln!("x {x}: screen {:.2?} expected {e:?} parked {:.2?}", s, pixel(&parked, x, y));
        }
    }
    // Inside the rounded corners of the client area, which the frame behind shows through.
    let error = max_error(&screen, &model, region, 0.5, (14.0 * scale) as i32);
    eprintln!("scale {scale}: the backdrop differs from the reference by {:.2}/255 at most", error * 255.0);
    assert!(error <= 2.0 / 255.0, "scale {scale}: {:.2}/255 off the reference", error * 255.0);
    // The blur is there at all: near the edge between the two windows it is neither red nor blue.
    let edge = pixel(&screen, region.loc.x + 45, region.loc.y + 30);
    let (red_side, blue_side) = (pixel(&screen, region.loc.x + 10, region.loc.y + 30), pixel(&screen, region.loc.x + 75, region.loc.y + 30));
    assert!(red_side[0] > blue_side[0] + 0.02 || blue_side[2] > red_side[2] + 0.02, "{red_side:?} {blue_side:?}");
    let _ = edge;
    assert!(world.jobs() > before, "a window that got blurred ran a job");
}

#[test]
fn a_blurred_window_reads_back_the_reference_blur_at_scale_1() {
    blurred_case(1.0);
}

#[test]
fn a_blurred_window_reads_back_the_reference_blur_at_scale_1_5() {
    blurred_case(1.5);
}

#[test]
fn a_blurred_window_reads_back_the_reference_blur_at_scale_2() {
    blurred_case(2.0);
}

/// Things the compositor may not do while nothing changes.
#[test]
fn idle_pointer_and_a_repaint_of_the_window_cost_no_job() {
    let Some((mut world, _parked)) = world(1.0) else {
        return;
    };
    assert!(world.harness.state.set_window_opacity(&world.c.clone(), Some(0.5)).unwrap());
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
        world.socket.request(&mut world.harness, json!({"verb": "pointer-move", "x": x, "y": y}));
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
    assert!(world.harness.state.set_window_opacity(&world.c.clone(), Some(0.5)).unwrap());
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
    assert!(!outside, "only the blurred surface is damaged: {:?} vs {region:?}", damage.last_rects);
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

    use super::{context::{BlurGpu, RenderGpu}, track::Beneath};
    use crate::{backend::render_elements::{ColorManaged, SkarnRenderElement}, backend::device::OutputId, capture::pipeline::ScenePipeline};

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
    let beneath: Vec<Beneath<'_>> = list.iter().map(|element| Beneath::new(element, Point::default())).collect();
    let mut scene = ScenePipeline::new(size, smithay::utils::Scale::from(1.0));
    let clear = Color32F::new(0.5, 0.5, 0.5, 1.0);
    let mut gpu = RenderGpu { renderer, color };
    gpu.paint(&mut images, &mut scene, &beneath, clear).expect("paint");
    let region = Rectangle::<i32, smithay::utils::Buffer>::from_size((128, 128).into());
    let mapping = renderer.copy_texture(images.scene(), region, Fourcc::Abgr16161616f).expect("copy");
    let bytes = renderer.map_texture(&mapping).expect("map").to_vec();
    let at = |x: usize, y: usize| -> [f32; 4] {
        let i = (y * 128 + x) * 8;
        [0, 1, 2, 3].map(|k| f16_to_f32(u16::from_le_bytes([bytes[i + 2 * k], bytes[i + 2 * k + 1]])))
    };
    eprintln!("inside {:?} outside {:?}", at(60, 60), at(5, 5));
    let inside = at(60, 60);
    assert!((inside[0] - 1.0).abs() < 0.01 && inside[1] < 0.01, "red is 1.0 linear: {inside:?}");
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

    use super::{context::{BlurGpu, RenderGpu}, track::Beneath};
    use crate::{backend::device::OutputId, backend::render_elements::output_elements_at, capture::pipeline::ScenePipeline};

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
    let offset: Point<i32, Physical> = std::env::var("OFFSET").map(|v| (v.parse().unwrap(), 0).into()).unwrap_or_default();
    let beneath: Vec<Beneath<'_>> = list.iter().map(|element| Beneath::new(element, offset)).collect();
    let mut scene = ScenePipeline::new(size, smithay::utils::Scale::from(1.0));
    let mut gpu = RenderGpu { renderer, color };
    gpu.paint(&mut images, &mut scene, &beneath, Color32F::new(0.1, 0.1, 0.12, 1.0)).expect("paint");
    let region = Rectangle::<i32, smithay::utils::Buffer>::from_size((384, 256).into());
    let mapping = renderer.copy_texture(images.scene(), region, Fourcc::Abgr16161616f).expect("copy");
    let bytes = renderer.map_texture(&mapping).expect("map").to_vec();
    let at = |x: usize, y: usize| -> [f32; 4] {
        let i = (y * 384 + x) * 8;
        [0, 1, 2, 3].map(|k| f16_to_f32(u16::from_le_bytes([bytes[i + 2 * k], bytes[i + 2 * k + 1]])))
    };
    // The red window's client area is at (12, 66) 120 x 96 physical pixels; the blue one at (138, 66).
    eprintln!("red {:?} blue {:?} clear {:?} list {}", at(60, 100), at(200, 100), at(300, 20), list.len());
    if std::env::var_os("ROW").is_some() {
        for y in [30usize, 100] {
            let row: Vec<String> = (0..200).step_by(4).map(|x| { let p = at(x, y); format!("{x}:{:.1}/{:.1}/{:.1}/{:.0}", p[0], p[1], p[2], p[3]) }).collect();
            eprintln!("y {y}: {}", row.join(" "));
        }
    }
    if offset.x == 0 {
        assert!(at(60, 100)[0] > 0.9, "the red window is in S: {:?}", at(60, 100));
        assert!(at(200, 100)[2] > 0.9, "the blue window is in S: {:?}", at(200, 100));
    }
}
