//! The Bluetooth popup's scenes (05 §5.6, package BT.2): `panel-bt-list` (connected, paired and
//! nearby devices, named above unnamed), `panel-bt-kinds-1` to `-3` (every device kind's glyph:
//! look at them whenever a glyph changes), `panel-bt-expanded` (a paired device's details),
//! `panel-bt-forget` (the Forget question), `panel-bt-capped` (the scan stopped, "Scan again"),
//! `panel-bt-busy` (a spinner, a failure, the agent line), `panel-bt-off`, `panel-bt-blocked`,
//! `panel-bt-none` (no adapter), `panel-bt-empty` (nothing paired, nothing nearby).
//!
//! Each runs on a bar that shows both buttons, like the NB.0 scenes in `net.rs`, and is checked the
//! same way: one element per primitive, the anchors it must show (and those it must not), the card
//! above its button, the pixels against the CPU model, the golden, and an idle second render that
//! damages nothing.

use super::*;
use crate::panel::{
    bluetooth::{self, BLUETOOTH},
    component::PanelActivation,
    config::ShowInBar,
    fixtures_bt,
    host::{Anchor, MouseButton},
};
use skarn_panel_proto::{
    common::Unavailable,
    panel::{
        AgentState, AgentWhy, Airplane, BtDeviceId, BtFailure, BtOp, BtPromptKind, BtRfkill, BtStatus, Object, Service,
        ServiceState,
    },
};

/// One scene: what the helper says, what is clicked, and what must be on the screen.
struct Scene<'a> {
    base: &'a str,
    objects: Vec<Object>,
    /// The Bluetooth service's state (`None`: ready).
    state: Option<ServiceState>,
    /// Widgets of the popup to click, in order, before the render.
    clicks: Vec<WidgetId>,
    /// Anchors that must be on the screen, and ones that must not.
    present: &'a [&'a str],
    absent: &'a [&'a str],
}

/// Every Bluetooth scene at `output`.
pub(crate) fn preview_bt(
    renderer: &mut VulkanRenderer,
    decorations: &DecorationsConfig,
    output: &PreviewOutput,
    dir: &Path,
    report: &mut Report,
) -> Result<(), Box<dyn Error>> {
    let status = fixtures_bt::status();
    let mut run = |scene: Scene<'_>| scene_of(renderer, decorations, output, dir, report, scene);

    run(Scene {
        base: "panel-bt-list",
        objects: fixtures_bt::objects(),
        state: None,
        clicks: Vec::new(),
        present: &[
            "bluetooth:switch",
            "bluetooth:scan",
            "bluetooth:row:1",
            "bluetooth:row:5",
        ],
        absent: &["bluetooth:message", "bluetooth:agent"],
    })?;
    run(Scene {
        base: "panel-bt-kinds-1",
        objects: fixtures_bt::kinds_objects(0..7),
        state: None,
        clicks: Vec::new(),
        present: &["bluetooth:row:100", "bluetooth:row:106"],
        absent: &[],
    })?;
    run(Scene {
        base: "panel-bt-kinds-2",
        objects: fixtures_bt::kinds_objects(7..13),
        state: None,
        clicks: Vec::new(),
        present: &["bluetooth:row:107", "bluetooth:row:112"],
        absent: &[],
    })?;
    run(Scene {
        base: "panel-bt-kinds-3",
        objects: fixtures_bt::kinds_objects(13..19),
        state: None,
        clicks: Vec::new(),
        present: &["bluetooth:row:113", "bluetooth:row:118"],
        absent: &[],
    })?;
    run(Scene {
        base: "panel-bt-expanded",
        objects: fixtures_bt::objects(),
        state: None,
        clicks: vec![bluetooth::row_widget(BtDeviceId(2))],
        present: &["bluetooth:row:2:trust", "bluetooth:row:2:forget"],
        absent: &["bluetooth:row:2:forget:yes"],
    })?;
    run(Scene {
        base: "panel-bt-forget",
        objects: fixtures_bt::objects(),
        state: None,
        clicks: vec![
            bluetooth::row_widget(BtDeviceId(2)),
            bluetooth::forget_widget(BtDeviceId(2)),
        ],
        present: &["bluetooth:row:2:forget:yes", "bluetooth:row:2:forget:no"],
        absent: &["bluetooth:row:2:forget"],
    })?;
    let capped = vec![
        Object::BtStatus(BtStatus {
            discovering: false,
            scan_capped: true,
            airplane: Some(Airplane {
                all_soft_blocked: false,
            }),
            ..status.clone()
        }),
        Object::BtAdapter(fixtures_bt::adapter()),
    ]
    .into_iter()
    .chain(fixtures_bt::devices().into_iter().map(Object::BtDevice))
    .collect();
    run(Scene {
        base: "panel-bt-capped",
        objects: capped,
        state: None,
        clicks: Vec::new(),
        present: &["bluetooth:scan", "bluetooth:airplane"],
        absent: &[],
    })?;
    let mut busy: Vec<Object> = fixtures_bt::objects();
    busy[0] = Object::BtStatus(BtStatus {
        agent: AgentState::NotRegistered(AgentWhy::Refused),
        ..status.clone()
    });
    for object in &mut busy {
        if let Object::BtDevice(device) = object {
            match device.id.0 {
                2 => device.failure = Some(BtFailure::HostDown),
                3 => device.op = BtOp::Pairing,
                4 => device.op = BtOp::Connecting,
                _ => {}
            }
        }
    }
    run(Scene {
        base: "panel-bt-busy",
        objects: busy,
        state: None,
        clicks: Vec::new(),
        present: &["bluetooth:agent", "bluetooth:row:2:action"],
        absent: &["bluetooth:row:3:action", "bluetooth:row:4:action"],
    })?;
    let mut off_adapter = fixtures_bt::adapter();
    off_adapter.powered = false;
    run(Scene {
        base: "panel-bt-off",
        objects: vec![Object::BtStatus(status.clone()), Object::BtAdapter(off_adapter.clone())],
        state: None,
        clicks: Vec::new(),
        present: &["bluetooth:switch", "bluetooth:turn-on", "bluetooth:message"],
        absent: &["bluetooth:scan"],
    })?;
    run(Scene {
        base: "panel-bt-blocked",
        objects: vec![
            Object::BtStatus(BtStatus {
                rfkill: BtRfkill::HardBlocked,
                ..status.clone()
            }),
            Object::BtAdapter(off_adapter),
        ],
        state: None,
        clicks: Vec::new(),
        present: &["bluetooth:switch", "bluetooth:message"],
        absent: &["bluetooth:turn-on"],
    })?;
    run(Scene {
        base: "panel-bt-none",
        objects: vec![Object::BtStatus(BtStatus {
            hardware: false,
            discovering: false,
            ..status.clone()
        })],
        state: None,
        clicks: Vec::new(),
        present: &["bluetooth:message"],
        absent: &["bluetooth:switch"],
    })?;
    run(Scene {
        base: "panel-bt-empty",
        objects: vec![Object::BtStatus(status), Object::BtAdapter(fixtures_bt::adapter())],
        state: None,
        clicks: Vec::new(),
        present: &["bluetooth:switch", "bluetooth:scan"],
        absent: &["bluetooth:message"],
    })?;
    let with_prompt = |kind: BtPromptKind, local: bool| {
        let mut objects = fixtures_bt::objects();
        objects.push(Object::BtPrompt(fixtures_bt::prompt(kind, local)));
        objects
    };
    run(Scene {
        base: "panel-bt-pair-confirm",
        objects: with_prompt(
            BtPromptKind::Confirm {
                passkey: "004242".into(),
            },
            true,
        ),
        state: None,
        clicks: Vec::new(),
        present: &[
            "bluetooth:prompt",
            "bluetooth:prompt:code",
            "bluetooth:prompt:accept",
            "bluetooth:prompt:reject",
        ],
        absent: &["bluetooth:switch"],
    })?;
    run(Scene {
        base: "panel-bt-pair-passkey-entry",
        objects: with_prompt(BtPromptKind::EnterPasskey, true),
        state: None,
        clicks: Vec::new(),
        present: &["bluetooth:prompt:field", "bluetooth:prompt:accept"],
        absent: &["bluetooth:prompt:code"],
    })?;
    run(Scene {
        base: "panel-bt-pair-display-passkey",
        objects: with_prompt(
            BtPromptKind::DisplayPasskey {
                passkey: "123456".into(),
                entered: 2,
            },
            true,
        ),
        state: None,
        clicks: Vec::new(),
        present: &["bluetooth:prompt:code", "bluetooth:prompt:reject"],
        absent: &["bluetooth:prompt:accept"],
    })?;
    run(Scene {
        base: "panel-bt-pair-pin",
        objects: with_prompt(BtPromptKind::EnterPin, true),
        state: None,
        clicks: Vec::new(),
        present: &["bluetooth:prompt:field"],
        absent: &["bluetooth:prompt:code"],
    })?;
    run(Scene {
        base: "panel-bt-pair-authorize",
        objects: with_prompt(
            BtPromptKind::AuthorizeService {
                service: "audio playback".into(),
            },
            false,
        ),
        state: None,
        clicks: Vec::new(),
        present: &[
            "bluetooth:prompt:accept",
            "bluetooth:prompt:trust",
            "bluetooth:prompt:reject",
        ],
        absent: &[],
    })?;
    run(Scene {
        base: "panel-bt-notrunning",
        objects: vec![Object::BtStatus(BtStatus {
            discovering: false,
            ..fixtures_bt::status()
        })],
        state: Some(ServiceState::Unavailable {
            reason: Unavailable::NotRunning,
            detail: String::new(),
        }),
        clicks: Vec::new(),
        present: &["bluetooth:message", "bluetooth:copy"],
        absent: &["bluetooth:switch"],
    })
}

fn scene_of(
    renderer: &mut VulkanRenderer,
    decorations: &DecorationsConfig,
    output: &PreviewOutput,
    dir: &Path,
    report: &mut Report,
    spec: Scene<'_>,
) -> Result<(), Box<dyn Error>> {
    let host_size = output.logical();
    let scale = Scale::from(output.scale);
    let mut deco = Decorations::new(decorations);
    deco.text_renderer();
    renderer.set_output_color(output.color);
    let no_pictures = Pictures::none();
    let mut target = renderer.create_buffer(output.fourcc(), (output.size.w, output.size.h).into())?;

    let name = output.name(spec.base);
    let mut config = PanelConfig::default();
    config.network.show_in_bar = ShowInBar::Always;
    config.bluetooth.show_in_bar = ShowInBar::Always;
    // A command that is named is shown without looking for the program: the same scene on every
    // machine.
    config.bluetooth.settings_command = toml_command("bluetooth-settings");
    let mut scene = BarScene::with_config(decorations, config, output);
    scene
        .ui
        .world
        .services
        .insert(Service::Bluetooth, spec.state.unwrap_or(ServiceState::Ready));
    scene.ui.world.services.insert(Service::Network, ServiceState::Ready);
    let model = fixtures_bt::model_of(spec.objects);
    for component in &mut scene.ui.components {
        component.model_changed(&model, &scene.ui.world);
    }
    scene.ui.bump(&mut scene.host, scene.bar);
    scene.settle(&mut deco);
    let popup = scene.open_popup(PopupId::Bluetooth);
    scene.settle(&mut deco);
    for widget in &spec.clicks {
        let (world, open) = (&scene.ui.world, scene.ui.popup.as_mut().expect("the popup is open"));
        let cx = world.cx(fixtures::OUTPUT, None);
        open.popup.activate(
            &cx,
            *widget,
            PanelActivation::Click {
                button: MouseButton::Left,
                double: false,
            },
        );
        scene.ui.bump(&mut scene.host, popup);
        scene.settle(&mut deco);
    }
    let surfaces = [scene.bar, popup];
    let mut layers = Layers::new(host_size);
    let mut tracker = OutputDamageTracker::new(output.size, scale, Transform::Normal);
    let (elements, whole) = layers.elements(renderer, &mut deco, &scene, &surfaces, output);
    render(renderer, &mut tracker, &mut target, 0, &elements)?;
    report.check(
        &format!("{name}: elements"),
        whole,
        "one element per primitive but missing icons",
    );
    let card = scene.host.rect(popup).unwrap_or_default();
    let button = scene.widget(BLUETOOTH);
    let anchors: Vec<Anchor> = scene.host.anchors(fixtures::OUTPUT, &scene.ui);
    let has = |key: &str| anchors.iter().any(|anchor| anchor.key == key);
    let missing: Vec<&&str> = spec.present.iter().filter(|key| !has(key)).collect();
    let unwanted: Vec<&&str> = spec.absent.iter().filter(|key| has(key)).collect();
    let button_open = anchors.iter().any(|a| a.rect == button && a.state.open);
    report.check(
        &format!("{name}: the card"),
        missing.is_empty()
            && unwanted.is_empty()
            && button_open
            && card.size.w == bluetooth::POPUP_WIDTH
            && card.size.h <= bluetooth::POPUP_MAX_HEIGHT
            && card.loc.y + card.size.h + 5 == button.loc.y
            && card.loc.x + card.size.w <= host_size.w,
        format!("card {card:?} above the button {button:?}, missing {missing:?}, unwanted {unwanted:?}"),
    );
    let pixels = read(renderer, &target, output.fourcc())?;
    let path = dir.join(format!("{name}.png"));
    write_png(&path, output, &pixels)?;
    println!("wrote {}", path.display());
    let frames = layers.frames(&scene, &surfaces);
    check_pixels(&name, output, &pixels, &frames, &no_pictures, report);

    // Drawn again, nothing changed: nothing is damaged (a scene with a busy device moves its
    // spinner, so only the idle ones are asked).
    scene.settle(&mut deco);
    let (elements, _) = layers.elements(renderer, &mut deco, &scene, &surfaces, output);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?;
    report.check(
        &format!("{name}: idle second render"),
        damage.is_none(),
        format!("damage {damage:?}"),
    );
    Ok(())
}

/// `[panel.bluetooth] settings_command` as the config reads it.
fn toml_command(text: &str) -> crate::panel::config::SettingsCommand {
    crate::panel::config::SettingsCommand::try_from(text.to_owned()).expect("a plain command")
}
