//! The Network popup's scenes (05 §5.6, package NET.2): `panel-net-list` (the connected cable and
//! the Wi-Fi networks, one row opened to its details), `panel-net-failed` (a failed attempt, a
//! connection being made, a cable that is out), `panel-net-saved` (the Saved networks page),
//! `panel-net-bar` (the bar's button for a connection that needs a login) and one scene per state
//! of the list area that is not a list (`panel-net-empty-*`): Wi-Fi off, airplane mode, scanning,
//! nothing found, NetworkManager not installed, the helper away (stale), and the portal and agent
//! lines above a list. NET.3 adds the password and hidden-network scenes.
//!
//! Each runs on the bar with the Network button, is checked like the other popup scenes (one
//! element per primitive, the anchors, the card above its button, an idle second render damaging
//! nothing) and writes its PNG, whose golden is blessed separately once the picture was looked at.

use super::*;
use crate::panel::{
    component::PanelActivation,
    config::ShowInBar,
    core::model::{PanelModel, Staged},
    fixtures_net,
    host::MouseButton,
    network::{self, NETWORK, popup},
};
use skarn_panel_proto::{
    common::Unavailable,
    panel::{
        AgentState, AgentWhy, Airplane, ConnState, Connectivity, Domain, NetFailure, NetPrompt, NetRow, NetRowId,
        NetStatus, Object, PrimaryLink, PromptId, SecretKind, Service, ServiceState, WifiRadio, WifiSecurity,
    },
};

/// What a scene shows and checks.
struct Spec {
    base: &'static str,
    service: ServiceState,
    objects: Vec<Object>,
    /// The helper is away.
    stale: bool,
    /// Rows to open (clicked) in order, then widgets to click.
    open_rows: Vec<NetRowId>,
    click: Vec<WidgetId>,
    /// Text pasted into the field the clicks focused.
    paste: Option<&'static str>,
    /// `(anchor key, expected label)`; a `None` label only needs the anchor to be there.
    anchors: Vec<(&'static str, Option<&'static str>)>,
    /// Anchors that must not be there.
    absent: Vec<&'static str>,
    /// Whether the popup is open (the bar scene is not).
    popup: bool,
    /// A row is cut by the scroll viewport's edge: its primitives outside it make no element.
    cut: bool,
}

impl Spec {
    fn new(base: &'static str, objects: Vec<Object>) -> Spec {
        Spec {
            base,
            service: ServiceState::Ready,
            objects,
            stale: false,
            open_rows: Vec::new(),
            click: Vec::new(),
            paste: None,
            anchors: Vec::new(),
            absent: Vec::new(),
            popup: true,
            cut: false,
        }
    }
}

fn status(change: impl FnOnce(&mut NetStatus)) -> NetStatus {
    let mut status = fixtures_net::status();
    change(&mut status);
    status
}

fn wifi_device() -> Object {
    Object::NetDevice(fixtures_net::devices()[0].clone())
}

/// All of this package's scenes at `output`.
pub(crate) fn run(
    renderer: &mut VulkanRenderer,
    decorations: &DecorationsConfig,
    output: &PreviewOutput,
    dir: &Path,
    report: &mut Report,
) -> Result<(), Box<dyn Error>> {
    let full = fixtures_net::objects_with_ethernet();

    let mut details = Spec::new("panel-net-details", full.clone());
    details.open_rows = vec![NetRowId(1)];
    details.cut = true;
    details.anchors = vec![
        ("network:row:5", Some("Wired connection 1 · Connected · 1 Gbit/s")),
        ("network:row:1", Some("HomeNet · Connected · 866 Mbit/s")),
        ("network:row:1:detail:0", Some("IPv4: 192.168.1.23/24")),
        ("network:row:1:auto", None),
        ("network:row:1:forget", None),
    ];

    let mut list = Spec::new("panel-net-list", full.clone());
    list.anchors = vec![
        ("network:row:5", Some("Wired connection 1 · Connected · 1 Gbit/s")),
        ("network:row:1", Some("HomeNet · Connected · 866 Mbit/s")),
        ("network:row:3", Some("Neighbour · WPA2")),
        ("network:row:4", Some("Guest · Open")),
        ("network:switch", None),
        ("network:saved", None),
    ];
    list.absent = vec!["network:row:6"];

    // A failed attempt, a connection being made, and a cable that is out.
    let failed_cafe = NetRow {
        failure: Some(NetFailure::WrongPassword),
        ..fixtures_net::rows()[1].clone()
    };
    let connecting = NetRow {
        conn: ConnState::Activating,
        ..fixtures_net::wifi_row(3, "Neighbour", 41, WifiSecurity::Wpa2Psk)
    };
    let mut failed = Spec::new(
        "panel-net-failed",
        vec![
            Object::NetStatus(status(|s| s.primary = PrimaryLink::None)),
            wifi_device(),
            Object::NetDevice(fixtures_net::devices()[1].clone()),
            Object::NetRow(fixtures_net::ethernet_row_unplugged()),
            Object::NetRow(failed_cafe),
            Object::NetRow(connecting),
            Object::NetRow(fixtures_net::wifi_row(4, "Guest", 25, WifiSecurity::None)),
        ],
    );
    failed.anchors = vec![
        ("network:row:5", Some("eno1 · Cable unplugged")),
        ("network:row:2", Some("Cafe · Wrong password")),
        ("network:row:3", Some("Neighbour · Authenticating")),
        ("network:row:3:action", Some("Cancel")),
    ];
    // The device of the connecting row is in NeedAuth in this scene.
    failed.objects[1] = Object::NetDevice(skarn_panel_proto::panel::NetDevice {
        state: skarn_panel_proto::panel::DeviceState::NeedAuth,
        ..fixtures_net::devices()[0].clone()
    });

    let mut saved = Spec::new("panel-net-saved", full.clone());
    saved.click = vec![popup::SAVED_BUTTON];
    saved.anchors = vec![
        ("network:back", None),
        ("network:saved:1", Some("HomeNet")),
        ("network:saved:2", Some("Cafe")),
        ("network:saved:6", Some("Office")),
        ("network:saved:6:forget", None),
    ];
    saved.absent = vec!["network:row:1", "network:saved"];

    let mut portal = Spec::new("panel-net-empty-portal", {
        let mut objects = full.clone();
        objects[0] = Object::NetStatus(NetStatus {
            primary: PrimaryLink::Wired,
            connectivity: Connectivity::Portal,
            portal_url: Some("http://portal.example/check".into()),
            agent: AgentState::NotRegistered(AgentWhy::Refused),
            ..fixtures_net::status()
        });
        objects
    });
    portal.anchors = vec![("network:portal", Some("Log in")), ("network:row:1", None)];

    let mut off = Spec::new(
        "panel-net-empty-wifi-off",
        vec![Object::NetStatus(fixtures_net::status_wifi_off()), wifi_device()],
    );
    off.anchors = vec![
        ("network:message", Some("Wi-Fi is off")),
        ("network:action", Some("Turn on")),
        ("network:switch", None),
    ];
    let mut airplane = Spec::new(
        "panel-net-empty-airplane",
        vec![
            Object::NetStatus(status(|s| {
                s.rfkill = Some(Airplane { all_soft_blocked: true });
                s.primary = PrimaryLink::None;
            })),
            wifi_device(),
        ],
    );
    airplane.anchors = vec![
        ("network:message", Some("Airplane mode is on")),
        ("network:action", Some("Turn off")),
        ("network:airplane", None),
    ];
    let mut scanning = Spec::new(
        "panel-net-empty-scanning",
        vec![
            Object::NetStatus(status(|s| {
                s.scanning = true;
                s.primary = PrimaryLink::None;
            })),
            wifi_device(),
        ],
    );
    scanning.anchors = vec![("network:message", Some("Looking for Wi-Fi networks…"))];
    let mut nothing = Spec::new(
        "panel-net-empty-nothing",
        vec![
            Object::NetStatus(status(|s| s.primary = PrimaryLink::None)),
            wifi_device(),
        ],
    );
    nothing.anchors = vec![
        ("network:message", Some("No networks found")),
        ("network:action", Some("Rescan")),
    ];
    let mut not_installed = Spec::new("panel-net-empty-not-installed", Vec::new());
    not_installed.service = ServiceState::Unavailable {
        reason: Unavailable::NotInstalled,
        detail: String::new(),
    };
    not_installed.anchors = vec![
        ("network:message", Some("NetworkManager is not installed")),
        ("network:copy", Some("Copy command")),
    ];
    let mut stale = Spec::new("panel-net-empty-stale", full.clone());
    stale.stale = true;
    stale.anchors = vec![("network:row:1", Some("HomeNet · Connected · 866 Mbit/s"))];

    let mut bar = Spec::new("panel-net-bar", {
        let mut objects = full.clone();
        objects[0] = Object::NetStatus(NetStatus {
            connectivity: Connectivity::Limited,
            ..NetStatus {
                primary: PrimaryLink::Wifi,
                ..fixtures_net::status()
            }
        });
        objects
    });
    bar.popup = false;
    bar.anchors = vec![("network", Some("wifi"))];

    // The password card: asked for a first connection, with a password that is too short; and
    // NetworkManager asking again after a wrong one, with a password long enough.
    let mut password = Spec::new("panel-net-password", full.clone());
    password.click = vec![popup::action_widget(NetRowId(3))];
    password.paste = Some("abc");
    password.anchors = vec![
        (
            "network:prompt",
            Some("Password for Neighbour · Type the password, then press Enter"),
        ),
        ("network:prompt:field", Some("•••")),
        ("network:prompt:connect", None),
        ("network:prompt:cancel", None),
    ];
    let mut retry = Spec::new("panel-net-password-retry", {
        let mut objects = full.clone();
        objects.push(Object::NetPrompt(NetPrompt {
            id: PromptId(1),
            row: Some(NetRowId(3)),
            name: "Neighbour".into(),
            kind: SecretKind::WifiPsk,
            retry: true,
            expires_in_s: 100,
        }));
        objects
    });
    retry.paste = Some("not-the-password");
    retry.anchors = vec![
        (
            "network:prompt",
            Some("Password for Neighbour · Wrong password, try again"),
        ),
        ("network:prompt:field", Some("••••••••••••••••")),
    ];
    let mut hidden = Spec::new("panel-net-hidden", full.clone());
    hidden.click = vec![popup::HIDDEN_BUTTON];
    hidden.paste = Some("Ghost");
    hidden.anchors = vec![
        ("network:hidden:ssid", Some("Ghost")),
        ("network:hidden:security:wpa", None),
        ("network:hidden:field", None),
        ("network:hidden:connect", None),
        ("network:back", None),
    ];
    hidden.absent = vec!["network:row:1"];

    for spec in [
        list,
        details,
        password,
        retry,
        hidden,
        failed,
        saved,
        portal,
        off,
        airplane,
        scanning,
        nothing,
        not_installed,
        stale,
        bar,
    ] {
        scene(renderer, decorations, output, dir, report, spec)?;
    }
    Ok(())
}

/// `text` pasted into the focused field of the open popup.
fn paste(scene: &mut BarScene, popup_surface: ShellId, text: &str) {
    let ui = &mut scene.ui;
    let cx = ui.world.cx(fixtures::OUTPUT, Some(NETWORK));
    if let Some(open) = ui.popup.as_mut() {
        open.popup.paste(&cx, text.to_owned());
    }
    ui.bump(&mut scene.host, popup_surface);
}

/// A click on `widget` of the open popup.
fn click(scene: &mut BarScene, popup_surface: ShellId, widget: WidgetId) {
    let ui = &mut scene.ui;
    let cx = ui.world.cx(fixtures::OUTPUT, Some(NETWORK));
    if let Some(open) = ui.popup.as_mut() {
        open.popup.activate(
            &cx,
            widget,
            PanelActivation::Click {
                button: MouseButton::Left,
                double: false,
            },
        );
    }
    ui.bump(&mut scene.host, popup_surface);
}

fn scene(
    renderer: &mut VulkanRenderer,
    decorations: &DecorationsConfig,
    output: &PreviewOutput,
    dir: &Path,
    report: &mut Report,
    spec: Spec,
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
    let mut scene = BarScene::with_config(decorations, config, output);
    scene.ui.world.services.insert(Service::Network, spec.service.clone());
    let mut model: PanelModel = fixtures::model();
    if !spec.objects.is_empty() {
        model
            .stage(Staged::Snapshot(Domain::Network))
            .expect("the fixture stays within the bounds");
        for object in &spec.objects {
            model
                .stage(Staged::Upsert(object.clone()))
                .expect("the fixture stays within the bounds");
        }
        model.apply_done().expect("the fixture applies");
    }
    if spec.stale {
        model.mark_stale();
    }
    for component in &mut scene.ui.components {
        component.model_changed(&model, &scene.ui.world);
    }
    scene.ui.bump(&mut scene.host, scene.bar);
    scene.settle(&mut deco);

    let mut surfaces = vec![scene.bar];
    let mut popup_surface = None;
    if spec.popup {
        let surface = scene.open_popup(PopupId::Network);
        scene.ui.bump(&mut scene.host, surface);
        scene.settle(&mut deco);
        // The popup was made from the component's view, which is the model's.
        for row in &spec.open_rows {
            click(&mut scene, surface, popup::row_widget(*row));
            scene.settle(&mut deco);
        }
        for widget in &spec.click {
            click(&mut scene, surface, *widget);
            scene.settle(&mut deco);
        }
        if let Some(text) = spec.paste {
            paste(&mut scene, surface, text);
            scene.settle(&mut deco);
        }
        surfaces.push(surface);
        popup_surface = Some(surface);
    }
    let mut layers = Layers::new(host_size);
    let mut tracker = OutputDamageTracker::new(output.size, scale, Transform::Normal);
    let (elements, whole) = layers.elements(renderer, &mut deco, &scene, &surfaces, output);
    render(renderer, &mut tracker, &mut target, 0, &elements)?;
    report.check(
        &format!("{name}: elements"),
        whole || spec.cut,
        "one element per primitive but missing icons",
    );
    let anchors = scene.host.anchors(fixtures::OUTPUT, &scene.ui);
    let find = |key: &str| anchors.iter().find(|anchor| anchor.key == key);
    let mut wrong: Vec<String> = Vec::new();
    for (key, label) in &spec.anchors {
        match (find(key), label) {
            (None, _) => wrong.push(format!("{key} missing")),
            (Some(anchor), Some(label)) if anchor.label.as_deref() != Some(*label) => {
                wrong.push(format!("{key} is {:?}, not {label:?}", anchor.label))
            }
            _ => {}
        }
    }
    for key in &spec.absent {
        if find(key).is_some() {
            wrong.push(format!("{key} should not be there"));
        }
    }
    let button = scene.widget(NETWORK);
    if let Some(surface) = popup_surface {
        let card = scene.host.rect(surface).unwrap_or_default();
        let open = anchors.iter().any(|anchor| anchor.rect == button && anchor.state.open);
        if !(open
            && card.size.w == network::POPUP_WIDTH
            && card.loc.y + card.size.h + 5 == button.loc.y
            && card.loc.x + card.size.w <= host_size.w)
        {
            wrong.push(format!("card {card:?} above the button {button:?}, open {open}"));
        }
    }
    if spec.stale
        && !anchors
            .iter()
            .filter(|a| a.key.starts_with("network:row:"))
            .all(|a| a.state.stale)
    {
        wrong.push("the rows of a stale popup are not stale".into());
    }
    report.check(
        &format!("{name}: the anchors"),
        wrong.is_empty(),
        format!("{wrong:?}, {} anchors", anchors.len()),
    );
    let pixels = read(renderer, &target, output.fourcc())?;
    let path = dir.join(format!("{name}.png"));
    write_png(&path, output, &pixels)?;
    println!("wrote {}", path.display());
    let frames = layers.frames(&scene, &surfaces);
    check_pixels(&name, output, &pixels, &frames, &no_pictures, report);

    // Drawn again, nothing changed: nothing is damaged (an idle popup repaints nothing).
    scene.settle(&mut deco);
    let (elements, _) = layers.elements(renderer, &mut deco, &scene, &surfaces, output);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?;
    report.check(
        &format!("{name}: idle second render"),
        damage.is_none(),
        format!("damage {damage:?}"),
    );
    // Silence the unused-import lint for the types the specs build from.
    let _ = WifiRadio::Absent;
    Ok(())
}
