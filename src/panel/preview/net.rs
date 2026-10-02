//! The Network and Bluetooth placeholder scenes (05 §5.6, package NB.0): `panel-net-popup` (the
//! Network popup above its button with "NetworkManager is not running" and the button that copies
//! the command) and `panel-bt-popup` (the Bluetooth popup with "Bluetooth is not installed"), each
//! on a bar that shows both buttons, checked as the other popup scenes are: one element per
//! primitive, the anchors, and an idle second render that damages nothing. NET.2 and BT.2 add
//! their scenes to this file's lists (`net-*`, `bt-*`).

use super::*;
use crate::panel::{
    bluetooth::{self, BLUETOOTH},
    config::ShowInBar,
    network::{self, NETWORK},
};
use skarn_panel_proto::{
    common::Unavailable,
    panel::{Service, ServiceState},
};

/// Both scenes at `output`.
pub(crate) fn preview_net(
    renderer: &mut VulkanRenderer,
    decorations: &DecorationsConfig,
    output: &PreviewOutput,
    dir: &Path,
    report: &mut Report,
) -> Result<(), Box<dyn Error>> {
    let not_running = ServiceState::Unavailable {
        reason: Unavailable::NotRunning,
        detail: String::new(),
    };
    let not_installed = ServiceState::Unavailable {
        reason: Unavailable::NotInstalled,
        detail: String::new(),
    };
    scene(
        renderer,
        decorations,
        output,
        dir,
        report,
        "panel-net-popup",
        PopupId::Network,
        NETWORK,
        (Service::Network, not_running),
        ("network:message", "NetworkManager is not running"),
        network::POPUP_WIDTH,
    )?;
    scene(
        renderer,
        decorations,
        output,
        dir,
        report,
        "panel-bt-popup",
        PopupId::Bluetooth,
        BLUETOOTH,
        (Service::Bluetooth, not_installed),
        ("bluetooth:message", "Bluetooth is not installed"),
        bluetooth::POPUP_WIDTH,
    )
}

#[allow(clippy::too_many_arguments)]
fn scene(
    renderer: &mut VulkanRenderer,
    decorations: &DecorationsConfig,
    output: &PreviewOutput,
    dir: &Path,
    report: &mut Report,
    base: &str,
    popup_id: PopupId,
    button_widget: WidgetId,
    service: (Service, ServiceState),
    message: (&str, &str),
    width: i32,
) -> Result<(), Box<dyn Error>> {
    let host_size = output.logical();
    let scale = Scale::from(output.scale);
    let mut deco = Decorations::new(decorations);
    deco.text_renderer();
    renderer.set_output_color(output.color);
    let no_pictures = Pictures::none();
    let mut target = renderer.create_buffer(output.fourcc(), (output.size.w, output.size.h).into())?;

    let name = output.name(base);
    let mut config = PanelConfig::default();
    config.network.show_in_bar = ShowInBar::Always;
    config.bluetooth.show_in_bar = ShowInBar::Always;
    let mut scene = BarScene::with_config(decorations, config, output);
    scene.ui.world.services.insert(service.0, service.1);
    let model = fixtures::model();
    for component in &mut scene.ui.components {
        component.model_changed(&model, &scene.ui.world);
    }
    scene.ui.bump(&mut scene.host, scene.bar);
    scene.settle(&mut deco);
    let popup = scene.open_popup(popup_id);
    scene.settle(&mut deco);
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
    let button = scene.widget(button_widget);
    let anchors = scene.host.anchors(fixtures::OUTPUT, &scene.ui);
    let label = |key: &str| anchors.iter().find(|a| a.key == key).and_then(|a| a.label.clone());
    let button_open = anchors.iter().any(|a| a.rect == button && a.state.open);
    report.check(
        &format!("{name}: the card"),
        label(message.0).as_deref() == Some(message.1)
            && button_open
            && card.size.w == width
            && card.loc.y + card.size.h + 5 == button.loc.y
            && card.loc.x + card.size.w <= host_size.w,
        format!("card {card:?} above the button {button:?}, {} anchors", anchors.len()),
    );
    let pixels = read(renderer, &target, output.fourcc())?;
    let path = dir.join(format!("{name}.png"));
    write_png(&path, output, &pixels)?;
    println!("wrote {}", path.display());
    let frames = layers.frames(&scene, &surfaces);
    check_pixels(&name, output, &pixels, &frames, &no_pictures, report);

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
