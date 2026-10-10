//! Evaluation, storage and the hooks, on a whole compositor ([`crate::input::seat_tests`]'s
//! harness): windows and layer surfaces of real clients, the rules of a config text, and the
//! counters of how often the engine ran. On a machine without a DRM render node the tests print
//! why and pass.

use smithay::{
    desktop::{layer_map_for_output, LayerSurface, Window},
    reexports::wayland_server::Resource,
    utils::SERIAL_COUNTER,
    wayland::seat::WaylandFocus,
};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

use super::{
    config::{BlurSetting, PanelKind},
    layer::LayerEffects,
    rules::{BlurMode, PanelSubject},
    state::EvalCounts,
    subject::panel_subject,
    window::{resolved, BlurRequest, WindowEffects},
};
use crate::{
    config::{parse, Config},
    input::seat_tests::{Harness, Toplevel},
    layer::seat_tests::Shell,
    panel::host::{Band, Place, SurfaceSpec},
    state::Skarn,
};

fn config(text: &str) -> Config {
    parse(text).unwrap_or_else(|err| panic!("the test config parses: {err}"))
}

fn one_output() -> Option<Harness> {
    let mut harness = Harness::new()?;
    harness.add_output("A", (1920, 1080), (0, 0));
    Some(harness)
}

/// The window of `toplevel`, once the compositor mapped it.
fn window_of(state: &Skarn, toplevel: &Toplevel) -> Window {
    let id = wayland_client::Proxy::id(&toplevel.surface).protocol_id();
    state
        .managed_windows()
        .find(|window| {
            window
                .wl_surface()
                .is_some_and(|surface| surface.id().protocol_id() == id)
        })
        .cloned()
        .expect("the window is managed")
}

fn counts(harness: &Harness) -> EvalCounts {
    harness.state.effects.counts()
}

fn opacity_of(window: &Window) -> Option<f32> {
    resolved(window).opacity
}

/// The layer surfaces of the first output, by namespace.
fn layers(harness: &Harness) -> Vec<(String, LayerSurface)> {
    let output = harness.state.space.outputs().next().cloned().expect("an output");
    let map = layer_map_for_output(&output);
    map.layers()
        .map(|layer| (layer.namespace().to_owned(), layer.clone()))
        .collect()
}

#[test]
fn a_window_is_evaluated_when_it_maps() {
    let Some(mut harness) = one_output() else {
        return;
    };
    let rules = config("[[window_rule]]\ntitle = \"seat.*\"\nopacity = 0.5\nblur = true\nblur_size = 9\n");
    harness.state.effects_apply_config(&rules);
    let mut app = harness.connect();
    // Mapped after the rules were applied: the title the client set before its first commit.
    let toplevel = app.window(&mut harness, 200, 100);
    let window = window_of(&harness.state, &toplevel);
    let effects = WindowEffects::of(&window);
    assert!(effects.evaluated());
    assert_eq!(opacity_of(&window), Some(0.5));
    assert_eq!(resolved(&window).blur, BlurMode::On);
    assert_eq!(resolved(&window).look.size, Some(9.0));
    assert_eq!(effects.matched(), [1]);
    assert!(counts(&harness).window >= 1);
}

#[test]
fn a_window_without_a_matching_rule_has_no_effects() {
    let Some(mut harness) = one_output() else {
        return;
    };
    harness
        .state
        .effects_apply_config(&config("[[window_rule]]\napp_id = \"nobody\"\nopacity = 0.5\n"));
    let mut app = harness.connect();
    let toplevel = app.window(&mut harness, 200, 100);
    let window = window_of(&harness.state, &toplevel);
    assert_eq!(resolved(&window).opacity_for(true, false), 1.0);
    assert_eq!(resolved(&window).blur, BlurMode::Default);
    assert!(WindowEffects::of(&window).matched().is_empty());
}

#[test]
fn a_retitle_evaluates_only_when_a_rule_reads_the_title() {
    let Some(mut harness) = one_output() else {
        return;
    };
    // No rule reads the title: a retitle builds nothing and resolves nothing.
    harness
        .state
        .effects_apply_config(&config("[[window_rule]]\napp_id = \"kitty\"\nopacity = 0.5\n"));
    let mut app = harness.connect();
    let toplevel = app.window(&mut harness, 200, 100);
    let window = window_of(&harness.state, &toplevel);
    let before = counts(&harness);
    for n in 0..10 {
        toplevel.set_title(&format!("title {n}"));
        app.sync(&mut harness);
    }
    assert_eq!(counts(&harness), before, "ten retitles cost the engine nothing");
    assert_eq!(opacity_of(&window), None);

    // A rule that reads it: the retitle moves the window into and out of the rule.
    harness
        .state
        .effects_apply_config(&config("[[window_rule]]\ntitle = \"^video.*\"\nopacity = 0.7\n"));
    assert_eq!(opacity_of(&window), None);
    toplevel.set_title("video call");
    app.sync(&mut harness);
    assert_eq!(opacity_of(&window), Some(0.7));
    let matched = counts(&harness);
    toplevel.set_title("chat");
    app.sync(&mut harness);
    assert_eq!(opacity_of(&window), None);
    assert!(counts(&harness).window > matched.window, "the retitle resolved");
}

#[test]
fn the_hash_skips_a_change_no_rule_reads() {
    let Some(mut harness) = one_output() else {
        return;
    };
    // The app id is read by no rule: changing it does not even build a subject.
    harness
        .state
        .effects_apply_config(&config("[[window_rule]]\ntitle = \".*\"\nopacity = 0.9\n"));
    let mut app = harness.connect();
    let toplevel = app.window(&mut harness, 200, 100);
    let window = window_of(&harness.state, &toplevel);
    let before = counts(&harness);
    toplevel.set_app_id("org.example.app");
    app.sync(&mut harness);
    assert_eq!(counts(&harness), before, "the app id is not read by any rule");
    assert_eq!(opacity_of(&window), Some(0.9));

    // Asked anyway: a subject is built, its hash is the stored one, nothing resolves.
    assert!(!harness.state.effects_evaluate_window(&window));
    let after = counts(&harness);
    assert_eq!(after.window, before.window);
    assert_eq!(after.skipped, before.skipped + 1);
}

#[test]
fn the_app_id_is_read_when_a_rule_matches_it() {
    let Some(mut harness) = one_output() else {
        return;
    };
    harness
        .state
        .effects_apply_config(&config("[[window_rule]]\napp_id = \"kitty\"\nopacity_inactive = 0.6\n"));
    let mut app = harness.connect();
    let toplevel = app.window(&mut harness, 200, 100);
    let window = window_of(&harness.state, &toplevel);
    assert_eq!(resolved(&window).opacity_inactive, None);
    toplevel.set_app_id("kitty");
    app.sync(&mut harness);
    assert_eq!(resolved(&window).opacity_inactive, Some(0.6));
    assert_eq!(resolved(&window).opacity_for(false, false), 0.6);
    assert_eq!(resolved(&window).opacity_for(true, false), 1.0);
}

#[test]
fn a_focus_change_evaluates_both_windows_when_a_rule_reads_the_focus() {
    let Some(mut harness) = one_output() else {
        return;
    };
    harness
        .state
        .effects_apply_config(&config("[[window_rule]]\nfocused = false\nopacity = 0.5\n"));
    let mut app = harness.connect();
    let first = app.window(&mut harness, 200, 100);
    let second = app.window(&mut harness, 200, 100);
    let first = window_of(&harness.state, &first);
    let second = window_of(&harness.state, &second);
    // The newer window has the focus.
    assert_eq!(harness.state.focused_window(), Some(second.clone()));
    assert_eq!(opacity_of(&first), Some(0.5), "unfocused");
    assert_eq!(opacity_of(&second), None, "focused");

    harness.state.focus_window(&first, SERIAL_COUNTER.next_serial());
    assert_eq!(opacity_of(&first), None);
    assert_eq!(opacity_of(&second), Some(0.5));
}

#[test]
fn a_focus_change_costs_nothing_when_no_rule_reads_the_focus() {
    let Some(mut harness) = one_output() else {
        return;
    };
    harness
        .state
        .effects_apply_config(&config("[[window_rule]]\napp_id = \"kitty\"\nopacity = 0.5\n"));
    let mut app = harness.connect();
    let first = app.window(&mut harness, 200, 100);
    let _second = app.window(&mut harness, 200, 100);
    let first = window_of(&harness.state, &first);
    let before = counts(&harness);
    harness.state.focus_window(&first, SERIAL_COUNTER.next_serial());
    assert_eq!(counts(&harness), before);
}

#[test]
fn tags_are_evaluated_when_a_rule_reads_them() {
    let Some(mut harness) = one_output() else {
        return;
    };
    harness
        .state
        .effects_apply_config(&config("[[window_rule]]\ntag = \"work\"\nopacity = 0.75\n"));
    let mut app = harness.connect();
    let toplevel = app.window(&mut harness, 200, 100);
    let window = window_of(&harness.state, &toplevel);
    assert_eq!(opacity_of(&window), None);
    crate::ipc::window_data::IpcWindowData::of(&window).set_tag("work", true);
    harness.state.effects_tags_changed(&window);
    assert_eq!(opacity_of(&window), Some(0.75));
    crate::ipc::window_data::IpcWindowData::of(&window).set_tag("work", false);
    harness.state.effects_tags_changed(&window);
    assert_eq!(opacity_of(&window), None);
}

#[test]
fn a_reload_reevaluates_every_window_and_keeps_the_override() {
    let Some(mut harness) = one_output() else {
        return;
    };
    let mut app = harness.connect();
    let toplevel = app.window(&mut harness, 200, 100);
    let window = window_of(&harness.state, &toplevel);
    assert_eq!(opacity_of(&window), None);
    let generation = harness.state.effects.generation();

    harness
        .state
        .effects_apply_config(&config("[[window_rule]]\nopacity = 0.8\nblur = \"client\"\n"));
    assert_eq!(harness.state.effects.generation(), generation + 1);
    assert_eq!(opacity_of(&window), Some(0.8));
    assert_eq!(resolved(&window).blur, BlurMode::Client);

    // The IPC's override wins over the rules, and a reload does not take it back.
    assert_eq!(harness.state.set_window_opacity(&window, Some(0.3)), Ok(true));
    assert!(harness.state.set_window_blur(&window, BlurRequest::Off));
    assert_eq!(resolved(&window).opacity_for(true, false), 0.3);
    assert_eq!(resolved(&window).blur, BlurMode::Off);
    harness
        .state
        .effects_apply_config(&config("[[window_rule]]\nopacity = 0.9\n"));
    assert_eq!(resolved(&window).opacity_for(true, false), 0.3, "the override survives");
    assert_eq!(resolved(&window).blur, BlurMode::Off);
    assert_eq!(WindowEffects::of(&window).matched(), [1]);

    // Reset gives the rules back.
    assert_eq!(harness.state.set_window_opacity(&window, None), Ok(true));
    assert_eq!(harness.state.set_window_opacity(&window, None), Ok(false));
    assert!(harness.state.set_window_blur(&window, BlurRequest::Reset));
    assert_eq!(resolved(&window).opacity, Some(0.9));
    assert_eq!(resolved(&window).blur, BlurMode::Default);

    // A reload to no rules removes what the rules gave.
    harness.state.effects_apply_config(&Config::without_panel());
    assert_eq!(opacity_of(&window), None);
    assert!(WindowEffects::of(&window).matched().is_empty());
}

#[test]
fn the_config_apply_of_the_backend_reaches_the_effects() {
    let Some(mut harness) = one_output() else {
        return;
    };
    let mut app = harness.connect();
    let toplevel = app.window(&mut harness, 200, 100);
    let window = window_of(&harness.state, &toplevel);
    let generation = harness.state.effects.generation();
    harness.state.apply_config(&config("[[window_rule]]\nopacity = 0.65\n"));
    assert_eq!(harness.state.effects.generation(), generation + 1);
    assert_eq!(opacity_of(&window), Some(0.65));
}

#[test]
fn override_values_are_checked_and_blur_toggles() {
    let Some(mut harness) = one_output() else {
        return;
    };
    let mut app = harness.connect();
    let toplevel = app.window(&mut harness, 200, 100);
    let window = window_of(&harness.state, &toplevel);
    for bad in [0.0, 0.09, 1.01, f32::NAN] {
        assert!(harness.state.set_window_opacity(&window, Some(bad)).is_err(), "{bad}");
    }
    assert_eq!(opacity_of(&window), None);
    assert_eq!(harness.state.set_window_opacity(&window, Some(0.5)), Ok(true));

    assert!(harness.state.set_window_blur(&window, BlurRequest::Toggle));
    assert_eq!(resolved(&window).blur, BlurMode::On);
    assert!(harness.state.set_window_blur(&window, BlurRequest::Toggle));
    assert_eq!(resolved(&window).blur, BlurMode::Off);
    assert!(harness.state.set_window_blur(&window, BlurRequest::Client));
    assert_eq!(WindowEffects::of(&window).override_().blur, Some(BlurSetting::Client));
    assert!(
        !harness.state.set_window_blur(&window, BlurRequest::Client),
        "no change"
    );
}

#[test]
fn a_layer_surface_is_evaluated_by_namespace_and_layer() {
    let Some(mut harness) = one_output() else {
        return;
    };
    harness.state.effects_apply_config(&config(
        "[[layer_rule]]\nnamespace = \"rofi\"\nblur = true\nblur_size = 20\n\n\
         [[layer_rule]]\nlayer = \"top\"\nopacity = 0.9\n",
    ));
    let mut shell = Shell::connect(&mut harness);
    let _rofi = shell.layer_named(
        &mut harness,
        "rofi",
        None,
        zwlr_layer_shell_v1::Layer::Overlay,
        zwlr_layer_surface_v1::Anchor::empty(),
        (200, 100),
        zwlr_layer_surface_v1::KeyboardInteractivity::None,
    );
    let bar = shell.layer_named(
        &mut harness,
        "bar",
        None,
        zwlr_layer_shell_v1::Layer::Top,
        zwlr_layer_surface_v1::Anchor::Top,
        (300, 30),
        zwlr_layer_surface_v1::KeyboardInteractivity::None,
    );
    let layers = layers(&harness);
    let find = |name: &str| &layers.iter().find(|(namespace, _)| namespace == name).unwrap().1;
    let rofi_effects = LayerEffects::of(find("rofi"));
    let bar_effects = LayerEffects::of(find("bar"));
    assert_eq!(rofi_effects.resolved().blur, BlurMode::On);
    assert_eq!(rofi_effects.resolved().look.size, Some(20.0));
    assert_eq!(rofi_effects.resolved().opacity, None);
    assert_eq!(rofi_effects.resolution().matched, [1]);
    assert_eq!(bar_effects.resolved().opacity, Some(0.9));
    assert_eq!(bar_effects.resolved().blur, BlurMode::Default);
    assert_eq!(bar_effects.resolution().matched, [2]);

    // A reload moves the rules under the same surfaces.
    harness
        .state
        .effects_apply_config(&config("[[layer_rule]]\nnamespace = \"bar\"\nopacity = 0.4\n"));
    assert_eq!(bar_effects.resolved().opacity, Some(0.4));
    assert_eq!(rofi_effects.resolved().blur, BlurMode::Default);

    // A commit that changes nothing the rules read resolves nothing.
    let before = counts(&harness);
    bar.surface.commit();
    shell.sync(&mut harness);
    assert_eq!(counts(&harness).layer, before.layer);
}

#[test]
fn a_layer_moved_to_another_layer_is_resolved_again_at_its_commit() {
    let Some(mut harness) = one_output() else {
        return;
    };
    harness
        .state
        .effects_apply_config(&config("[[layer_rule]]\nlayer = \"overlay\"\nopacity = 0.5\n"));
    let mut shell = Shell::connect(&mut harness);
    let surface = shell.layer_named(
        &mut harness,
        "moves",
        None,
        zwlr_layer_shell_v1::Layer::Top,
        zwlr_layer_surface_v1::Anchor::empty(),
        (100, 100),
        zwlr_layer_surface_v1::KeyboardInteractivity::None,
    );
    let layers = layers(&harness);
    let layer = &layers[0].1;
    assert_eq!(LayerEffects::of(layer).resolved().opacity, None);
    surface.layer.set_layer(zwlr_layer_shell_v1::Layer::Overlay);
    surface.surface.commit();
    shell.sync(&mut harness);
    assert_eq!(LayerEffects::of(layer).resolved().opacity, Some(0.5));
}

#[test]
fn panel_surfaces_are_resolved_by_kind_with_the_generation() {
    let Some(mut harness) = one_output() else {
        return;
    };
    harness
        .state
        .effects_apply_config(&config("[[panel_rule]]\nkind = \"toast\"\nopacity = 0.8\n"));
    let generation = harness.state.effects.generation();
    let toast = SurfaceSpec::new(Band::Toast, "A", Place::BarStrip);
    let subject = panel_subject(&toast).expect("a toast has a kind");
    assert_eq!(
        subject,
        PanelSubject {
            kind: PanelKind::Toast,
            output: "A".into()
        }
    );
    let resolution = harness.state.effects.resolve_panel(&subject);
    assert_eq!(resolution.resolved().opacity, Some(0.8));
    assert_eq!(resolution.matched, [1]);
    assert_eq!(harness.state.effects.counts().panel, 1);
    // The bar's built-in default, and the band the rules do not address.
    let bar = panel_subject(&SurfaceSpec::bar("A")).unwrap();
    assert_eq!(bar.kind, PanelKind::Bar);
    assert_eq!(
        harness.state.effects.resolve_panel(&bar).resolved().look.xray,
        Some(true)
    );
    assert!(panel_subject(&SurfaceSpec::new(Band::Wallpaper, "A", Place::BarStrip)).is_none());
    // A reload moves the generation: a host re-resolves a surface whose own is older.
    harness.state.effects_apply_config(&Config::without_panel());
    assert_eq!(harness.state.effects.generation(), generation + 1);
    assert_eq!(harness.state.effects.resolve_panel(&subject).resolved().opacity, None);
}
