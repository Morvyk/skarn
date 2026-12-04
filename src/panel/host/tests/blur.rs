//! Panel blur as the display builds it (effects contract §6.3, §10.1; EFX.10): a headless compositor
//! that renders, the panel's surfaces under `[panel.effects]` tables, the lists the display builds
//! with the blur's backdrops and the frames read back through the test socket against the CPU
//! reference of `render::blur`. Without a render node the tests print why and pass.

use smithay::{
    backend::renderer::element::Element,
    utils::{Physical, Scale},
};

use super::*;
use crate::{
    backend::render_elements::{output_elements_with, OutputContent, SkarnRenderElement},
    color::OutputColorState,
    config::OutputConfig,
    decor::physical_rect,
    effects::{
        backdrop::look_of,
        blurred::BlurScene,
        context::{BlurContext, ListSpec, RenderGpu},
        render_tests::{presented, pump_for, surface_of, Image, TestSocket},
    },
    render::blur::{
        from_working, look_reference,
        plan::BlurPlan,
        reference::{blurred, Image as Scene},
        to_working,
    },
};

struct World {
    harness: Harness,
    output: Output,
    source: Rc<TestSource>,
    context: BlurContext,
    scale: f64,
}

/// A 640x480 output at `scale` with the panel on and its bar docked, `effects` as
/// `[panel.effects]` and `decorations` as `[decorations]` TOML, the wallpaper a
/// [`TestSurface::Split`].
fn world(scale: f64, effects: &str, decorations: &str) -> Option<World> {
    world_in(scale, effects, decorations, "floating = false\n")
}

/// [`world`] with `panel` as the keys of `[panel]`.
fn world_in(scale: f64, effects: &str, decorations: &str, panel: &str) -> Option<World> {
    let mut harness = Harness::new()?;
    if let Err(why) = headless_for_tests(&mut harness.state) {
        eprintln!("skipped: {why}");
        return None;
    }
    let spec = HeadlessOutputSpec::parse(&format!("{HEADLESS}=640x480@60")).unwrap();
    if scale != 1.0 {
        harness.state.config.outputs.insert(
            spec.name.clone(),
            OutputConfig {
                scale: Some(scale),
                ..OutputConfig::default()
            },
        );
    }
    let output = harness
        .state
        .add_headless_output(&spec)
        .expect("the output is added")
        .expect("the output is enabled");
    let source = Rc::new(TestSource::default());
    harness.state.panel.stand_in = Some(StandIn(Box::new(Shared(source.clone()))));
    let effects = effects.replace('[', "[panel.effects.");
    let text = format!("[panel]\n{panel}\n[decorations]\n{decorations}\n{effects}");
    let mut config = crate::config::parse(&text).unwrap_or_else(|err| panic!("the test config parses: {err}"));
    config.general.panel = true;
    harness.state.config = config.clone();
    harness.state.effects_apply_config(&config);
    harness.state.apply_panel_config(&Config::without_panel(), &config);
    harness.dispatch();
    let wallpaper = harness.state.panel.host.wallpaper(HEADLESS).expect("a wallpaper");
    source.set(wallpaper, TestSurface::Split);
    harness.state.panel.host.invalidate(wallpaper);
    Some(World {
        harness,
        output,
        source,
        context: BlurContext::default(),
        scale,
    })
}

/// A list the display builds for the output at monotonic time `now`, with the backdrops.
fn list(world: &mut World, now: Duration) -> (Vec<SkarnRenderElement>, OutputContent) {
    let id = world.output.user_data().get::<OutputId>().copied().unwrap();
    let color = surface_of(&world.harness, &world.output).color.state;
    let scale = Scale::from(world.scale);
    let config = world.harness.state.effects.blur().clone();
    let state = &mut world.harness.state;
    let renderer = &mut state.backend.devices.get_mut(&id.node).unwrap().renderer;
    let spec = ListSpec {
        scale,
        size: (640, 480).into(),
        color,
    };
    let mut blur = BlurScene::new(&mut world.context, &config, spec);
    let mut shell = state.panel.scene(now, false).expect("the panel has surfaces");
    shell.begin(&world.output, renderer, &mut state.decorations);
    let (list, _, content) = output_elements_with(
        &world.output,
        &state.space,
        &mut state.decorations,
        Vec::new(),
        renderer,
        &color,
        scale,
        &|_| false,
        Some(&mut shell),
        None,
        Some(&mut blur),
        None,
        false,
    );
    (list, content)
}

/// [`list`], then the blur's two phases; the jobs run.
fn run(world: &mut World, now: Duration) -> (Vec<SkarnRenderElement>, u64) {
    let id = world.output.user_data().get::<OutputId>().copied().unwrap();
    let color = surface_of(&world.harness, &world.output).color.state;
    let before = world.context.stats().jobs;
    let (list, content) = list(world, now);
    let renderer = &mut world.harness.state.backend.devices.get_mut(&id.node).unwrap().renderer;
    let clear = smithay::backend::renderer::Color32F::new(0.0, 0.0, 0.0, 1.0);
    let at = Instant::now();
    world
        .context
        .track(&list, content.xray_start.unwrap_or(list.len()), clear, at);
    let mut gpu = RenderGpu { renderer, color };
    world.context.execute(&mut gpu, &list, clear, at);
    (list, world.context.stats().jobs - before)
}

fn backdrops(list: &[SkarnRenderElement]) -> Vec<usize> {
    list.iter()
        .enumerate()
        .filter(|(_, element)| matches!(element, SkarnRenderElement::Backdrop(_)))
        .map(|(at, _)| at)
        .collect()
}

fn now(world: &World) -> Duration {
    world.harness.state.clock.now().into()
}

/// Opens a popup card at `at` (logical) of `kind`, with a shadow when `shadow`, at `opened`.
fn popup(
    world: &mut World,
    kind: PanelKind,
    at: (i32, i32),
    shadow: bool,
    animation: bool,
    opened: Duration,
) -> ShellId {
    let spec = SurfaceSpec {
        kind,
        shadow: shadow.then_some(ShadowStyle::POPUP),
        animation: animation.then_some(crate::ui::kit::time::Transition::POPUP),
        ..SurfaceSpec::new(Band::Popup, HEADLESS, Place::Fixed(at.into()))
    };
    let id = world.harness.state.panel.host.open(spec, opened);
    world.source.set(id, TestSurface::Popup);
    id
}

const POPUPS: &str = "[popups]\nblur = true\n";

#[test]
fn the_backdrop_is_below_the_shadow_which_is_below_the_frame() {
    let Some(mut world) = world(1.0, POPUPS, "") else {
        return;
    };
    let opened = now(&world);
    let id = popup(&mut world, PanelKind::Launcher, (100, 150), true, false, opened);
    let (list, _) = run(&mut world, opened + Duration::from_secs(1));
    let at = backdrops(&list);
    assert_eq!(at.len(), 1, "{list:?}");
    let at = at[0];
    let shadow = list
        .iter()
        .position(|e| matches!(e, SkarnRenderElement::Shadow(_)))
        .unwrap();
    assert_eq!(
        at,
        shadow + 1,
        "the backdrop is right behind the shadow, so the shadow is not beneath it"
    );
    // The frame's own fills are in front of the shadow, at the card.
    let scale = Scale::from(1.0);
    assert!(
        shadow > 0 && matches!(list[shadow - 1], SkarnRenderElement::Solid(_)),
        "{:?}",
        list[shadow - 1]
    );
    let card = world.harness.state.panel.host.rect(id).unwrap();
    assert_eq!(list[at].geometry(scale), card.to_physical_precise_round(1.0));
    // The card's corners (radius 8) are not opaque: the backdrop is rounded like the card.
    let opaque: i32 = list[at]
        .opaque_regions(scale)
        .into_iter()
        .map(|r| r.size.w * r.size.h)
        .sum();
    assert!(opaque > 0 && opaque < card.size.w * card.size.h, "{opaque}");
    // Stable across frames: the same element id.
    let first = list[at].id().clone();
    let (list, jobs) = run(&mut world, opened + Duration::from_secs(2));
    assert_eq!(*list[backdrops(&list)[0]].id(), first);
    assert_eq!(jobs, 0, "nothing changed: no job");
}

#[test]
fn a_fading_popup_blurs_with_the_transitions_alpha() {
    let alpha = |list: &[SkarnRenderElement]| list[backdrops(list)[0]].alpha();
    // Without a shadow the picture is made once, at the first frame, and only the alpha moves.
    let Some(mut world) = world(1.0, POPUPS, "") else {
        return;
    };
    let opened = now(&world);
    popup(&mut world, PanelKind::Launcher, (100, 150), false, true, opened);
    let (early, first_jobs) = run(&mut world, opened + Duration::from_millis(20));
    let (late, later_jobs) = run(&mut world, opened + Duration::from_millis(60));
    let (done, done_jobs) = run(&mut world, opened + Duration::from_millis(300));
    let (a, b, c) = (alpha(&early), alpha(&late), alpha(&done));
    assert!(a < b && b < 1.0 && c == 1.0, "{a} {b} {c}");
    assert_eq!((first_jobs, later_jobs, done_jobs), (1, 0, 0));
    // The alpha is a change of the element: its commit does not move, the tracker sees the alpha.
    assert_eq!(
        early[backdrops(&early)[0]].current_commit(),
        done[backdrops(&done)[0]].current_commit()
    );
}

#[test]
fn a_card_with_a_shadow_blurs_once_while_it_fades() {
    // The shadow is in front of the backdrop, not in its beneath list: its alpha, which follows
    // the transition, is no change beneath the blur.
    let Some(mut world) = world(1.0, POPUPS, "") else {
        return;
    };
    let opened = now(&world);
    popup(&mut world, PanelKind::Launcher, (100, 150), true, true, opened);
    let jobs: Vec<u64> = [20, 60, 100, 200, 300]
        .iter()
        .map(|ms| run(&mut world, opened + Duration::from_millis(*ms)).1)
        .collect();
    assert_eq!(jobs, [1, 0, 0, 0, 0]);
}

#[test]
fn a_hover_in_a_blurred_bar_costs_no_job_and_the_bar_shares_an_xray_slot() {
    let Some(mut world) = world(1.0, "[bar]\nblur = true\n[toast]\nblur = true\nblur_xray = true\n", "") else {
        return;
    };
    let opened = now(&world);
    let toast = world.harness.state.panel.host.open(
        SurfaceSpec::new(Band::Toast, HEADLESS, Place::Fixed((300, 100).into())),
        opened,
    );
    world.source.set(toast, TestSurface::Popup);
    let t = opened + Duration::from_secs(1);
    let (list, jobs) = run(&mut world, t);
    assert_eq!(backdrops(&list).len(), 2, "{list:?}");
    assert_eq!(jobs, 1, "the bar and the toast share one xray slot");
    assert_eq!(world.context.jobs(), 1);
    let commits: Vec<_> = backdrops(&list).iter().map(|at| list[*at].current_commit()).collect();

    // The pointer over a button: the button's fill changes, the backdrop does not.
    let bar = world.harness.state.panel.host.bar(HEADLESS).unwrap();
    world.harness.state.panel.host.state_mut(bar).unwrap().hover = Some(bar_button(1));
    let (list, jobs) = run(&mut world, t + Duration::from_millis(10));
    assert_eq!(jobs, 0, "a hover re-blurs nothing");
    let after: Vec<_> = backdrops(&list).iter().map(|at| list[*at].current_commit()).collect();
    assert_eq!(commits, after, "and damages no backdrop");
    // Neither does a repaint of the bar's content (the clock's minute).
    world.source.bump(bar);
    let (list, jobs) = run(&mut world, t + Duration::from_millis(20));
    assert_eq!(jobs, 0);
    let after: Vec<_> = backdrops(&list).iter().map(|at| list[*at].current_commit()).collect();
    assert_eq!(commits, after);
}

#[test]
fn toasts_tooltips_and_menus_blur_by_their_kinds_and_the_lock_never_does() {
    let text = "[all]\nblur = true\n";
    let Some(mut world) = world(1.0, text, "") else {
        return;
    };
    let opened = now(&world);
    let host = &mut world.harness.state.panel.host;
    let toast = host.open(
        SurfaceSpec::new(Band::Toast, HEADLESS, Place::Fixed((20, 100).into())),
        opened,
    );
    let tip = host.open(
        SurfaceSpec {
            input: false,
            kind: PanelKind::Tooltip,
            ..SurfaceSpec::new(Band::Popup, HEADLESS, Place::Fixed((300, 300).into()))
        },
        opened,
    );
    for id in [toast, tip] {
        world.source.set(id, TestSurface::Popup);
    }
    let (list, _) = run(&mut world, opened + Duration::from_secs(1));
    // The bar, the toast and the tooltip.
    assert_eq!(backdrops(&list).len(), 3, "{list:?}");

    // The secure band asked with a scene builds nothing, whatever the rules say.
    let lock = world
        .harness
        .state
        .panel
        .host
        .open(SurfaceSpec::new(Band::Secure, HEADLESS, Place::Cover), opened);
    world.source.set(lock, TestSurface::Lock);
    assert!(!world.harness.state.panel.host.effects(lock).unwrap().blurred());
    let id = world.output.user_data().get::<OutputId>().copied().unwrap();
    let color = OutputColorState::SDR;
    let config = world.harness.state.effects.blur().clone();
    let state = &mut world.harness.state;
    let view = OutputView {
        lit: true,
        fullscreen: false,
        locked: true,
    };
    state.panel.host.set_output(HEADLESS, (640, 480).into(), 1.0, view);
    let renderer = &mut state.backend.devices.get_mut(&id.node).unwrap().renderer;
    let spec = ListSpec {
        scale: Scale::from(1.0),
        size: (640, 480).into(),
        color,
    };
    let mut blur = BlurScene::new(&mut world.context, &config, spec);
    let mut shell = state.panel.scene(opened + Duration::from_secs(1), false).unwrap();
    let secure = shell.band(
        Band::Secure,
        &world.output,
        renderer,
        &mut state.decorations,
        Scale::from(1.0),
        &color,
        Some(&mut blur),
    );
    assert!(!secure.is_empty());
    assert!(backdrops(&secure).is_empty());
}

/// The frame after the changes so far, read back: frames are asked for until the output stops
/// presenting new ones (a frame without damage is not presented).
fn screen(world: &mut World, socket: &mut TestSocket) -> Image {
    for _ in 0..3 {
        let before = presented(&world.harness, &world.output);
        world.harness.state.schedule_repaint_all();
        let until = Instant::now() + Duration::from_millis(300);
        let output = world.output.clone();
        let mut seen = false;
        while Instant::now() < until && !seen {
            pump_for(&mut world.harness, Duration::from_millis(10));
            seen = presented(&world.harness, &output) > before;
        }
    }
    socket.readback(&mut world.harness)
}

fn pixel(image: &Image, x: i32, y: i32) -> [f32; 3] {
    image.pixels[y as usize * image.width + x as usize]
}

/// The largest channel difference between `screen` and the CPU reference of the backdrop of
/// `region`, from `beneath`, over a grid inside the region inset by `inset` pixels.
#[allow(clippy::too_many_arguments)]
fn error_against_reference(
    world: &World,
    screen: &Image,
    beneath: &Image,
    region: Rectangle<i32, Physical>,
    params: &crate::effects::BlurParams,
    inset: i32,
    over: Option<([f32; 3], f32)>,
    shadow: Option<(Rectangle<i32, Physical>, ShadowStyle)>,
) -> f32 {
    let color = surface_of(&world.harness, &world.output).color.state;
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
    let model = blurred(&scene, &plan);
    let look = look_of(params);
    let mut worst = 0.0f32;
    let mut samples = 0;
    let mut y = region.loc.y + inset;
    while y < region.loc.y + region.size.h - inset {
        let mut x = region.loc.x + inset;
        while x < region.loc.x + region.size.w - inset {
            let c = model.at((x - rs.loc.x) as usize, (y - rs.loc.y) as usize);
            let mut expected = from_working(&color, look_reference(c, &look, (x as u32, y as u32)));
            if let Some((card, style)) = shadow {
                // The card's shadow is drawn over the blur (black, the style's alpha, blurred box).
                let f = world.scale as f32;
                let rect = [
                    card.loc.x as f32,
                    card.loc.y as f32 + style.offset.1 as f32 * f,
                    card.size.w as f32,
                    card.size.h as f32,
                ];
                let p = (x as f32 + 0.5, y as f32 + 0.5);
                // Not under the card itself (its hole, the card's corner).
                let hole = [card.loc.x as f32, card.loc.y as f32, card.size.w as f32, card.size.h as f32];
                let coverage = crate::render::shadow_coverage(p, rect, style.radii.map(|r| r * f), style.blur * f)
                    * crate::render::outside_hole(p, hole, style.radii[0] * f);
                for value in &mut expected {
                    *value *= 1.0 - coverage * f32::from(style.color.a) / 255.0;
                }
            }
            if let Some((colour, alpha)) = over {
                // The card's own translucent fill, over the backdrop, in the output's encoding.
                for k in 0..3 {
                    expected[k] = alpha * colour[k] + (1.0 - alpha) * expected[k];
                }
            }
            let shown = pixel(screen, x, y);
            for k in 0..3 {
                worst = worst.max((shown[k] - expected[k]).abs());
            }
            samples += 1;
            x += 3;
        }
        y += 3;
    }
    assert!(samples > 50, "{samples} samples");
    worst
}

fn transparent() -> &'static str {
    "panel_background = \"#00000000\"\npanel_card = \"#00000000\"\npanel_border = \"#00000000\"\n"
}

fn bar_case(scale: f64) {
    let Some(mut world) = world(scale, "[bar]\nblur = true\n", transparent()) else {
        return;
    };
    let mut socket = TestSocket::connect(&mut world.harness, "efx10-bar");
    let bar = world.harness.state.panel.host.bar(HEADLESS).unwrap();
    let rect = world.harness.state.panel.host.rect(bar).unwrap();
    let region = physical_rect((0, 0).into(), rect, Scale::from(scale));
    let fx = world.harness.state.panel.host.effects(bar).unwrap().clone();
    assert!(fx.blur.xray && fx.blurred());
    // What is beneath an xray bar is the wallpaper: the same scene with the blur off (and no shadow).
    let off = crate::config::parse("[panel.effects.bar]\nblur = false\n").unwrap();
    world.harness.state.effects_apply_config(&off);
    let beneath = screen(&mut world, &mut socket);
    let on = crate::config::parse("[panel.effects.bar]\nblur = true\n").unwrap();
    world.harness.state.effects_apply_config(&on);
    let shown = screen(&mut world, &mut socket);
    let error = error_against_reference(
        &world,
        &shown,
        &beneath,
        region,
        &fx.blur,
        (3.0 * scale) as i32,
        None,
        None,
    );
    eprintln!("bar at {scale}: {:.2}/255 off the reference", error * 255.0);
    assert!(error <= 2.0 / 255.0, "{:.2}/255", error * 255.0);
    // It is a blur: the split's edge is not sharp inside the bar.
    let mid = region.loc.y + region.size.h / 2;
    let (left, edge) = (pixel(&shown, 300, mid), pixel(&shown, 320, mid));
    assert!((left[0] - edge[0]).abs() > 0.02, "{left:?} {edge:?}");
}

/// A floating bar: its card's blur and its own shadow (the theme's, [`ShadowStyle::bar`]) read
/// back as the reference inside the card, away from the rounded corners.
fn floating_bar_case(scale: f64) {
    let panel = "floating = true\nmargin = 8\nradius = 14\n";
    let Some(mut world) = world_in(scale, "[bar]\nblur = true\n", transparent(), panel) else {
        return;
    };
    let mut socket = TestSocket::connect(&mut world.harness, "efx10-float");
    let bar = world.harness.state.panel.host.bar(HEADLESS).unwrap();
    let rect = world.harness.state.panel.host.rect(bar).unwrap();
    // The card is inset by the margin at the sides and the bottom; the host drew the shape.
    let (w, h) = ((640.0 / scale).round() as i32, (480.0 / scale).round() as i32);
    assert_eq!(rect, Rectangle::new((8, h - 8 - 46).into(), (w - 16, 46).into()));
    let spec = world.harness.state.panel.host.spec(bar).unwrap().clone();
    assert_eq!(spec.corner_radii, [14.0; 4]);
    assert_eq!(spec.shadow, Some(ShadowStyle::bar(14.0)));
    let region = physical_rect((0, 0).into(), rect, Scale::from(scale));
    let fx = world.harness.state.panel.host.effects(bar).unwrap().clone();
    assert!(fx.blur.xray && fx.blurred());
    // What is beneath the card is the wallpaper alone: the same scene with the blur off and the
    // bar docked (a transparent strip, no shadow).
    let text = format!("[panel]\n{panel}\n[decorations]\n{}", transparent());
    let floating = crate::config::parse(&format!("{text}\n[panel.effects.bar]\nblur = true\n")).unwrap();
    let mut docked = crate::config::parse(&format!("{text}\n[panel.effects.bar]\nblur = false\n")).unwrap();
    docked.panel.floating = false;
    docked.general.panel = true;
    let mut floating = floating;
    floating.general.panel = true;
    world.harness.state.apply_panel_config(&floating, &docked);
    world.harness.state.effects_apply_config(&docked);
    let beneath = screen(&mut world, &mut socket);
    world.harness.state.apply_panel_config(&docked, &floating);
    world.harness.state.effects_apply_config(&floating);
    let shown = screen(&mut world, &mut socket);
    let error = error_against_reference(
        &world,
        &shown,
        &beneath,
        region,
        &fx.blur,
        (17.0 * scale) as i32,
        None,
        Some((region, ShadowStyle::bar(14.0))),
    );
    eprintln!("floating bar at {scale}: {:.2}/255 off the reference", error * 255.0);
    assert!(error <= 2.0 / 255.0, "{:.2}/255", error * 255.0);
}

#[test]
fn a_blurred_floating_bar_reads_back_the_reference_at_scale_1() {
    floating_bar_case(1.0);
}

#[test]
fn a_blurred_floating_bar_reads_back_the_reference_at_scale_1_5() {
    floating_bar_case(1.5);
}

#[test]
fn a_blurred_bar_reads_back_the_reference_at_scale_1() {
    bar_case(1.0);
}

#[test]
fn a_blurred_bar_reads_back_the_reference_at_scale_1_5() {
    bar_case(1.5);
}

fn popup_case(scale: f64, shadow: bool) {
    // 40 % is the clamp's floor with blur on: the popup background lifts to it.
    let decorations = format!("{}panel_popup_background = \"#30609010\"\n", transparent());
    let Some(mut world) = world(scale, POPUPS, &decorations) else {
        return;
    };
    assert_eq!(
        world.harness.state.panel.theme.popup.a, 102,
        "the clamp is lifted to 40 %"
    );
    let mut socket = TestSocket::connect(&mut world.harness, "efx10-popup");
    let beneath = screen(&mut world, &mut socket);
    let opened = now(&world);
    let id = popup(
        &mut world,
        PanelKind::Launcher,
        (100, 60),
        shadow,
        false,
        opened - Duration::from_secs(5),
    );
    let shown = screen(&mut world, &mut socket);
    let rect = world.harness.state.panel.host.rect(id).unwrap();
    let region = physical_rect((0, 0).into(), rect, Scale::from(scale));
    let fx = world.harness.state.panel.host.effects(id).unwrap().clone();
    // The field and its text are in the card's top 44 px: look inside an inset of 48 px.
    let error = error_against_reference(
        &world,
        &shown,
        &beneath,
        region,
        &fx.blur,
        (48.0 * scale) as i32,
        Some(([0x30, 0x60, 0x90].map(|v| v as f32 / 255.0), 102.0 / 255.0)),
        shadow.then_some((region, ShadowStyle::POPUP)),
    );
    eprintln!("popup at {scale}: {:.2}/255 off the reference", error * 255.0);
    assert!(error <= 2.0 / 255.0, "{:.2}/255", error * 255.0);
}

#[test]
fn a_blurred_popup_reads_back_the_reference_at_scale_1() {
    popup_case(1.0, false);
}

#[test]
fn a_blurred_popup_reads_back_the_reference_at_scale_1_5() {
    popup_case(1.5, false);
}

#[test]
fn a_blurred_popup_with_a_shadow_reads_back_the_reference_at_scale_1() {
    popup_case(1.0, true);
}

#[test]
fn a_blurred_popup_with_a_shadow_reads_back_the_reference_at_scale_1_5() {
    popup_case(1.5, true);
}
