//! The fixture the panel's unit tests and `--ui-preview` scenes draw from (03 §5.4, 04 §2.5,
//! contract A12): one output, a [`DeskView`] and a [`PanelModel`], made up and always the same, so
//! a scene's pixels and a test's expectations do not depend on the machine.
//!
//! The framework's part is the desk (six windows of four apps on three of four workspaces, one
//! urgent, one minimised, workspace 2 active) and the clock (2026-09-27 14:05:10 UTC, frozen).
//! Each component appends what it draws from the helper's model to [`model`] (A): its domain's
//! objects, staged and applied as a `Done` applies them.

// The components' tests and scenes read what they need of it (CMP.*).
#![allow(dead_code)]

use std::time::Duration;

use skarn_ipc::model::{Window, Workspace};
use skarn_panel_proto::panel::{
    App, AppAction, AppId, AudioDefaults, AudioDevice, AudioNode, Availability, DeviceId, Domain, Favourites, IconRef,
    ImageId, ItemId, Launch, MainCategories, MenuKind, MenuNode, MenuTree, NodeId, NodeKind, NotifAction, NotifId,
    Notification, Object, Prefs, Profile, RichText, Span, StreamApp, Toggle, Tooltip, TrayCategory, TrayItem,
    TrayStatus, Urgency,
};
// The wallpapers (CMP.13).
use skarn_panel_proto::panel::{FolderState, WallpaperFolder, WallpaperId, WallpaperItem};
// The clipboard manager (CMP.12).
use skarn_panel_proto::panel::{ClipEntry, ClipId, ClipKind, FileItem};

use super::{
    core::model::{PanelModel, Staged},
    desk::{DeskView, OutputFacts},
};
use crate::{
    decor::{IconSource, Rgba},
    ui::kit::{rect, time::WallTime},
};

/// The fixture's output: 1280 × 720 logical pixels at the origin.
pub const OUTPUT: &str = "PREVIEW-1";
pub const OUTPUT_SIZE: (i32, i32) = (1280, 720);

/// The fixture's wall clock: Sunday 27 September 2026, 14:05:10 UTC.
pub const UNIX_MS: i64 = 1_790_517_910_000;

/// The fixture's wall time at monotonic `mono` (frozen: the same instant whatever `mono` is).
pub fn wall(mono: Duration) -> WallTime {
    WallTime {
        mono,
        unix_ms: UNIX_MS,
        utc_offset_s: 0,
        provisional: false,
    }
}

/// The fixture's apps: (desktop id, name).
const APPS: [(&str, &str); 4] = [
    ("firefox", "Firefox"),
    ("org.kde.konsole", "Konsole"),
    ("org.kde.dolphin", "Dolphin"),
    ("code", "Visual Studio Code"),
];

/// Window `n` of the fixture (1-based listing order): its app, workspace, and whether it is
/// focused, minimised or urgent.
const WINDOWS: [(usize, &str, bool, bool, bool); 6] = [
    (0, "1", false, false, false),
    (0, "1", false, false, false),
    (1, "2", true, false, false),
    (2, "2", false, true, false),
    (3, "3", false, false, true),
    (1, "3", false, false, false),
];

/// The fixture's desk (see the module documentation).
pub fn desk() -> DeskView {
    let windows: Vec<Window> = WINDOWS
        .iter()
        .enumerate()
        .map(|(index, &(app, workspace, focused, minimized, urgent))| {
            let n = index as i32;
            Window {
                id: format!("w{}", index + 1),
                created_seq: index as u64 + 1,
                title: format!("{} {}", APPS[app].1, index + 1),
                app_id: APPS[app].0.to_owned(),
                pid: Some(1000 + index as u32),
                workspace: Some(workspace.to_owned()),
                output: Some(OUTPUT.to_owned()),
                geometry: skarn_ipc::model::Rect {
                    x: 60 + 40 * n,
                    y: 40 + 30 * n,
                    width: 640,
                    height: 420,
                },
                focused,
                focus_seq: if focused { 10 } else { index as u64 + 1 },
                minimized,
                urgent,
                visible: workspace == "2" && !minimized,
                floating: true,
                ..Window::default()
            }
        })
        .collect();
    let workspace = |number: u32| {
        let id = number.to_string();
        let members = windows
            .iter()
            .filter(|window| window.workspace.as_deref() == Some(id.as_str()))
            .count() as u32;
        Workspace {
            id: id.clone(),
            number: Some(number),
            name: None,
            label: id,
            special: false,
            output: Some(OUTPUT.to_owned()),
            active: number == 2,
            focused: number == 2,
            urgent: number == 3,
            persistent: number == 4,
            windows: members,
            ..Workspace::default()
        }
    };
    let mut workspaces: Vec<Workspace> = (1..=4).map(workspace).collect();
    // A special workspace, never a pill.
    workspaces.push(Workspace {
        id: "special:magic".into(),
        name: Some("magic".into()),
        label: "magic".into(),
        special: true,
        output: Some(OUTPUT.to_owned()),
        ..Workspace::default()
    });
    DeskView {
        generation: 1,
        active_window: windows
            .iter()
            .find(|window| window.focused)
            .map(|window| window.id.clone()),
        windows,
        workspaces,
        outputs: vec![OutputFacts {
            name: OUTPUT.to_owned(),
            logical: rect(0, 0, OUTPUT_SIZE.0, OUTPUT_SIZE.1),
            scale: 1.0,
            lit: true,
            fullscreen_shown: false,
            bar_flat: false,
        }],
        focused_output: Some(OUTPUT.to_owned()),
        locked: false,
        icons: WINDOWS
            .iter()
            .enumerate()
            .map(|(index, &(app, ..))| {
                let icon = IconSource {
                    app_id: APPS[app].0.to_owned(),
                    ..IconSource::default()
                };
                (format!("w{}", index + 1), icon)
            })
            .collect(),
    }
}

/// The desktop actions of the fixture's apps (the opened apps' menu, CMP.5): (app, action id,
/// name).
const ACTIONS: [(&str, &str, &str); 3] = [
    ("firefox", "new-window", "New Window"),
    ("firefox", "new-private-window", "New Private Window"),
    ("org.kde.konsole", "NewTab", "New Tab"),
];

/// An app of the catalogue.
fn app(id: &str, name: &str) -> App {
    let actions = ACTIONS
        .iter()
        .filter(|(app, ..)| *app == id)
        .map(|&(_, action, name)| AppAction {
            id: action.into(),
            name: name.into(),
            icon: IconRef::None,
            launch: Launch::Exec {
                argv: vec![id.into(), format!("--{action}")],
                cwd: None,
                terminal: false,
            },
        })
        .collect();
    App {
        id: AppId(id.into()),
        name: name.into(),
        generic_name: String::new(),
        comment: String::new(),
        keywords: Vec::new(),
        icon: IconRef::Name(id.into()),
        // The launcher's categories (CMP.7).
        categories: desk_app_categories(id),
        startup_wm_class: None,
        launch: Launch::Exec {
            argv: vec![id.into()],
            cwd: None,
            terminal: false,
        },
        actions,
        path: format!("/usr/share/applications/{id}.desktop"),
    }
}

// ---- the launcher (CMP.7) -----------------------------------------------------------------

/// The launcher's favourites, in the order they were added: two of the desk's apps, and one no
/// longer installed (kept, never shown).
pub const FAVOURITES: [&str; 3] = ["org.kde.dolphin", "firefox", "org.example.gone"];

/// The launcher's catalogue besides the desk's four apps (03 §5.4: forty in all, every
/// category): (desktop id, name, generic name, keywords, categories).
const LAUNCHER_APPS: [(&str, &str, &str, &str, MainCategories); 36] = [
    (
        "org.kde.elisa",
        "Elisa",
        "Music Player",
        "audio;songs",
        MainCategories::AUDIO_VIDEO,
    ),
    (
        "vlc",
        "VLC media player",
        "Media Player",
        "video;movie",
        MainCategories::AUDIO_VIDEO,
    ),
    (
        "org.kde.kdenlive",
        "Kdenlive",
        "Video Editor",
        "",
        MainCategories::AUDIO_VIDEO,
    ),
    (
        "org.kde.kate",
        "Kate",
        "Advanced Text Editor",
        "editor;code",
        MainCategories::DEVELOPMENT.union(MainCategories::UTILITY),
    ),
    (
        "org.kde.kdevelop",
        "KDevelop",
        "Integrated Development Environment",
        "ide",
        MainCategories::DEVELOPMENT,
    ),
    (
        "org.kde.lokalize",
        "Lokalize",
        "Translation Tool",
        "po",
        MainCategories::DEVELOPMENT,
    ),
    (
        "org.kde.kalzium",
        "Kalzium",
        "Periodic Table",
        "chemistry",
        MainCategories::EDUCATION.union(MainCategories::SCIENCE),
    ),
    (
        "org.kde.kwordquiz",
        "KWordQuiz",
        "Flash Card Trainer",
        "",
        MainCategories::EDUCATION,
    ),
    (
        "org.kde.kpat",
        "KPatience",
        "Patience Card Game",
        "solitaire",
        MainCategories::GAME,
    ),
    (
        "org.kde.kmines",
        "KMines",
        "Minesweeper-like Game",
        "",
        MainCategories::GAME,
    ),
    ("steam", "Steam", "", "games", MainCategories::GAME),
    (
        "org.kde.krita",
        "Krita",
        "Digital Painting",
        "paint;draw",
        MainCategories::GRAPHICS,
    ),
    (
        "gimp",
        "GNU Image Manipulation Program",
        "Image Editor",
        "photo",
        MainCategories::GRAPHICS,
    ),
    (
        "org.kde.gwenview",
        "Gwenview",
        "Image Viewer",
        "photo;picture",
        MainCategories::GRAPHICS,
    ),
    (
        "org.kde.okular",
        "Okular",
        "Document Viewer",
        "pdf",
        MainCategories::GRAPHICS.union(MainCategories::OFFICE),
    ),
    (
        "thunderbird",
        "Thunderbird",
        "Mail Client",
        "email",
        MainCategories::NETWORK,
    ),
    (
        "org.kde.konversation",
        "Konversation",
        "IRC Client",
        "chat",
        MainCategories::NETWORK,
    ),
    (
        "chromium",
        "Chromium",
        "Web Browser",
        "browser",
        MainCategories::NETWORK,
    ),
    (
        "libreoffice-writer",
        "LibreOffice Writer",
        "Word Processor",
        "document",
        MainCategories::OFFICE,
    ),
    (
        "libreoffice-calc",
        "LibreOffice Calc",
        "Spreadsheet",
        "table",
        MainCategories::OFFICE,
    ),
    (
        "org.kde.kalgebra",
        "KAlgebra",
        "Graph Calculator",
        "math",
        MainCategories::SCIENCE.union(MainCategories::EDUCATION),
    ),
    (
        "org.kde.kstars",
        "KStars",
        "Desktop Planetarium",
        "astronomy",
        MainCategories::SCIENCE,
    ),
    (
        "systemsettings",
        "System Settings",
        "",
        "preferences",
        MainCategories::SETTINGS,
    ),
    (
        "org.kde.kinfocenter",
        "Info Center",
        "System Information",
        "",
        MainCategories::SETTINGS.union(MainCategories::SYSTEM),
    ),
    (
        "pavucontrol",
        "Volume Control",
        "",
        "sound;mixer",
        MainCategories::SETTINGS.union(MainCategories::AUDIO_VIDEO),
    ),
    (
        "org.kde.plasma-systemmonitor",
        "System Monitor",
        "",
        "processes",
        MainCategories::SYSTEM,
    ),
    (
        "org.kde.partitionmanager",
        "KDE Partition Manager",
        "",
        "disk",
        MainCategories::SYSTEM,
    ),
    ("htop", "Htop", "Process Viewer", "", MainCategories::SYSTEM),
    (
        "org.kde.ark",
        "Ark",
        "Archiving Tool",
        "zip;tar",
        MainCategories::UTILITY,
    ),
    (
        "org.kde.kcalc",
        "KCalc",
        "Scientific Calculator",
        "calculator",
        MainCategories::UTILITY,
    ),
    (
        "org.kde.spectacle",
        "Spectacle",
        "Screenshot Capture Utility",
        "screenshot",
        MainCategories::UTILITY,
    ),
    ("org.kde.kwrite", "KWrite", "Text Editor", "", MainCategories::UTILITY),
    (
        "org.kde.filelight",
        "Filelight",
        "Disk Usage Analyzer",
        "",
        MainCategories::UTILITY.union(MainCategories::SYSTEM),
    ),
    ("wine", "Wine", "Windows Program Loader", "", MainCategories::empty()),
    ("zeal", "Zeal", "Documentation Browser", "docs", MainCategories::empty()),
    ("org.example.tool", "Äpfel Tool", "", "", MainCategories::empty()),
];

/// The desk's apps' categories in the launcher.
fn desk_app_categories(id: &str) -> MainCategories {
    match id {
        "firefox" => MainCategories::NETWORK,
        "org.kde.konsole" => MainCategories::SYSTEM,
        "org.kde.dolphin" => MainCategories::SYSTEM.union(MainCategories::UTILITY),
        "code" => MainCategories::DEVELOPMENT,
        _ => MainCategories::empty(),
    }
}

/// The launcher's catalogue besides the desk's apps (see [`LAUNCHER_APPS`]).
pub fn launcher_apps() -> Vec<App> {
    LAUNCHER_APPS
        .iter()
        .map(|&(id, name, generic, keywords, categories)| App {
            generic_name: generic.into(),
            keywords: keywords
                .split(';')
                .filter(|keyword| !keyword.is_empty())
                .map(str::to_owned)
                .collect(),
            categories,
            ..app(id, name)
        })
        .collect()
}

// ---- notifications (CMP.9) ----------------------------------------------------------------

/// The fixture's notification picture (the critical one's).
pub const NOTIFICATION_IMAGE: ImageId = ImageId([0x9c; 16]);

/// A notification of the fixture, `age_s` seconds old at the fixture's clock.
fn notification(id: u32, app: &str, summary: &str, body: Vec<Span>, age_s: i64) -> Notification {
    Notification {
        id: NotifId(id),
        app_name: app.into(),
        app_icon: IconRef::None,
        desktop_entry: None,
        sender_pids: Vec::new(),
        summary: summary.into(),
        body: RichText {
            spans: body,
            links: Vec::new(),
        },
        actions: Vec::new(),
        default_action: false,
        action_icons: false,
        image: None,
        urgency: Urgency::Normal,
        category: None,
        resident: false,
        transient: false,
        expire_timeout_ms: -1,
        received_unix_ms: UNIX_MS - age_s * 1000,
        alive: true,
    }
}

fn span(text: &str) -> Span {
    Span {
        text: text.into(),
        ..Span::default()
    }
}

/// The fixture's notifications (03 §5.4), oldest first: a day-old one, a critical one with a
/// picture, one whose only action is the unlabelled default, one with two actions and a link
/// in bold text, and a plain one from Firefox's window (matched by the sender's pid).
pub fn notifications() -> Vec<Notification> {
    let old = notification(
        1,
        "Discover",
        "Updates available",
        vec![span("12 packages can be upgraded.")],
        86_400 + 3600,
    );
    let mut critical = notification(
        2,
        "Power",
        "Battery low",
        vec![span("5 % left. Plug in the charger now.")],
        3 * 3600,
    );
    critical.urgency = Urgency::Critical;
    critical.app_icon = IconRef::Name("battery-caution".into());
    critical.image = Some(NOTIFICATION_IMAGE);
    let mut mail = notification(3, "Mail", "Anna", vec![span("Lunch at noon?")], 45 * 60);
    mail.default_action = true;
    mail.app_icon = IconRef::Name("mail-unread".into());
    let mut build = notification(
        4,
        "Konsole",
        "Build finished",
        vec![
            span("The "),
            Span {
                text: "release".into(),
                bold: true,
                ..Span::default()
            },
            span(" notes are at "),
            Span {
                text: "example.org".into(),
                underline: true,
                link: Some(0),
                ..Span::default()
            },
            span("."),
        ],
        2 * 60,
    );
    build.body.links = vec!["https://example.org/notes".into()];
    build.desktop_entry = Some(AppId("org.kde.konsole".into()));
    build.actions = vec![
        NotifAction {
            key: "show".into(),
            label: "Show".into(),
        },
        NotifAction {
            key: "rerun".into(),
            label: "Run again".into(),
        },
    ];
    let mut download = notification(
        5,
        "Firefox",
        "Download finished",
        vec![span("report.pdf has finished downloading.")],
        30,
    );
    // Firefox's first window (pid 1000), through the sender's parent.
    download.sender_pids = vec![4242, 1000];
    vec![old, critical, mail, build, download]
}

/// The helper's side of the fixture, as a `Done` would have applied it: the apps of the desk's
/// windows. The components append their domains here (A).
pub fn model() -> PanelModel {
    let mut model = PanelModel::default();
    let mut stage = |op| model.stage(op).expect("the fixture stays within the bounds");
    stage(Staged::Snapshot(Domain::Apps));
    for (id, name) in APPS {
        stage(Staged::Upsert(Object::App(app(id, name))));
    }
    // The launcher's catalogue and favourites (CMP.7).
    for app in launcher_apps() {
        stage(Staged::Upsert(Object::App(app)));
    }
    stage(Staged::Snapshot(Domain::Favourites));
    stage(Staged::Upsert(Object::Favourites(Favourites {
        ids: FAVOURITES.iter().map(|id| AppId((*id).into())).collect(),
    })));
    // Notifications and Do Not Disturb (CMP.9).
    stage(Staged::Snapshot(Domain::Notifications));
    for notification in notifications() {
        stage(Staged::Upsert(Object::Notification(notification)));
    }
    stage(Staged::Snapshot(Domain::Prefs));
    stage(Staged::Upsert(Object::Prefs(Prefs::default())));
    // The tray (CMP.8).
    stage(Staged::Snapshot(Domain::Tray));
    for item in tray_items() {
        stage(Staged::Upsert(Object::TrayItem(item)));
    }
    // Audio (CMP.10).
    stage(Staged::Snapshot(Domain::Audio));
    for object in audio() {
        stage(Staged::Upsert(object));
    }
    // The wallpapers (CMP.13): the folder, its pictures, and the chosen one in the prefs.
    stage(Staged::Snapshot(Domain::Wallpapers));
    stage(Staged::Upsert(Object::WallpaperFolder(WallpaperFolder {
        path: WALLPAPER_FOLDER.into(),
        state: FolderState::Ready,
        count: WALLPAPERS.len() as u32,
    })));
    for item in wallpapers() {
        stage(Staged::Upsert(Object::Wallpaper(item)));
    }
    stage(Staged::Upsert(Object::Prefs(Prefs {
        wallpaper: Some(format!("{WALLPAPER_FOLDER}/{}", WALLPAPERS[CURRENT_WALLPAPER].0)),
        ..Prefs::default()
    })));
    model.apply_done().expect("the fixture applies");
    model
}

// ---- the wallpapers (CMP.13) --------------------------------------------------------------

/// The fixture's wallpaper folder.
pub const WALLPAPER_FOLDER: &str = "/home/user/Pictures/Wallpapers";

/// The fixture's pictures: relative path and the colour of their stand-in thumbnail (and
/// picture).
pub const WALLPAPERS: [(&str, Rgba); 6] = [
    ("Nature/Fjord at dawn.jpg", Rgba::rgb(0x2e, 0x86, 0xab)),
    ("Nature/Forest.png", Rgba::rgb(0x3a, 0x8f, 0x4f)),
    ("Nature/Dunes.webp", Rgba::rgb(0xd8, 0xa4, 0x5a)),
    ("City/Night.png", Rgba::rgb(0x3b, 0x2f, 0x6e)),
    ("Space/Nebula.png", Rgba::rgb(0x9b, 0x3f, 0x8e)),
    ("Abstract.png", Rgba::rgb(0xc9, 0x4b, 0x3c)),
];

/// The chosen one of [`WALLPAPERS`].
pub const CURRENT_WALLPAPER: usize = 1;

/// The thumbnail of picture `n` of [`WALLPAPERS`].
pub fn wallpaper_thumb(n: usize) -> ImageId {
    ImageId([0xa0 + n as u8; 16])
}

/// The fixture's pictures, each with its thumbnail.
pub fn wallpapers() -> Vec<WallpaperItem> {
    WALLPAPERS
        .iter()
        .enumerate()
        .map(|(n, (rel_path, _))| WallpaperItem {
            id: WallpaperId(0x100 + n as u64),
            path: format!("{WALLPAPER_FOLDER}/{rel_path}"),
            rel_path: (*rel_path).into(),
            mtime_unix_s: 1_790_000_000,
            thumb: Some(wallpaper_thumb(n)),
        })
        .collect()
}

// ---- the tray (CMP.8) ---------------------------------------------------------------------

/// The tray item whose menu is [`tray_menu`], the one that only activates, and the one that
/// only has a menu.
pub const TRAY_NETWORK: ItemId = ItemId(1);
pub const TRAY_UPDATES: ItemId = ItemId(2);
pub const TRAY_CHAT: ItemId = ItemId(3);

/// Three tray items, in registration order: a network applet that is only a menu (with a
/// tooltip), an updater that only activates (with an overlay, asking for attention), and a chat
/// program that activates on a left click and has a menu.
pub fn tray_items() -> Vec<TrayItem> {
    let item = |id: ItemId, title: &str, icon: &str| TrayItem {
        id,
        generation: 1,
        title: title.into(),
        sni_id: title.to_lowercase(),
        category: TrayCategory::ApplicationStatus,
        status: TrayStatus::Active,
        icon: IconRef::Name(icon.into()),
        overlay: IconRef::None,
        tooltip: None,
        item_is_menu: false,
        has_menu: false,
        pid: Some(2000 + id.0 as u32),
    };
    vec![
        TrayItem {
            category: TrayCategory::Hardware,
            tooltip: Some(Tooltip {
                title: "Wi-Fi".into(),
                body: "Connected to Home\n72 %".into(),
            }),
            item_is_menu: true,
            has_menu: true,
            ..item(TRAY_NETWORK, "Network", "network-wireless")
        },
        TrayItem {
            category: TrayCategory::SystemServices,
            status: TrayStatus::NeedsAttention,
            overlay: IconRef::Name("emblem-important".into()),
            ..item(TRAY_UPDATES, "Updates", "system-software-update")
        },
        TrayItem {
            category: TrayCategory::Communications,
            has_menu: true,
            ..item(TRAY_CHAT, "Chat", "internet-chat")
        },
    ]
}

/// A dbusmenu node `id` labelled `label`, enabled, with nothing else.
fn menu_node(id: i32, label: &str) -> MenuNode {
    MenuNode {
        id,
        label: label.into(),
        access_key: None,
        kind: MenuKind::Normal,
        enabled: true,
        icon: IconRef::None,
        toggle: Toggle::None,
        shortcut: None,
        submenu: false,
        children: Vec::new(),
    }
}

/// A submenu node holding `children`.
fn menu_submenu(id: i32, label: &str, children: Vec<MenuNode>) -> MenuNode {
    MenuNode {
        submenu: true,
        children,
        ..menu_node(id, label)
    }
}

/// The network applet's menu, three levels deep as the helper answers `MenuOpen` with its
/// submenus read: a check, a submenu of radio items with a separator and a submenu of its own
/// (one row disabled), a separator, a row with a shortcut and an icon, and a submenu not read
/// yet.
pub fn tray_menu() -> MenuTree {
    let separator = |id| MenuNode {
        kind: MenuKind::Separator,
        ..menu_node(id, "")
    };
    let radio = |id, label, on| MenuNode {
        toggle: Toggle::Radio(on),
        ..menu_node(id, label)
    };
    let more = menu_submenu(
        24,
        "More Networks",
        vec![
            menu_node(241, "Guest"),
            MenuNode {
                enabled: false,
                ..menu_node(242, "Café")
            },
        ],
    );
    let wifi = menu_submenu(
        2,
        "Wi-Fi",
        vec![radio(21, "Home", true), radio(22, "Office", false), separator(23), more],
    );
    MenuTree {
        revision: 7,
        root: menu_submenu(
            0,
            "",
            vec![
                MenuNode {
                    toggle: Toggle::Check(true),
                    access_key: Some('E'),
                    ..menu_node(1, "Enable Networking")
                },
                wifi,
                separator(3),
                MenuNode {
                    shortcut: Some("Ctrl+I".into()),
                    icon: IconRef::Name("dialog-information".into()),
                    ..menu_node(4, "Connection Information")
                },
                menu_submenu(5, "VPN", Vec::new()),
                menu_node(6, "Quit"),
            ],
        ),
    }
}

// ---- the lock screen (CMP.14) --------------------------------------------------------------

/// The login name the lock screen shows in the fixture.
pub const LOCK_USER: &str = "alex";

/// The colour of the fixture's blurred wallpaper: CORE.3's one-eighth picture of an output, which
/// the blur leaves nearly one colour.
pub const LOCK_BLUR: crate::decor::Rgba = crate::decor::Rgba::rgb(0x3a, 0x5f, 0x8c);

/// The fixture's blurred wallpaper's key in the kit's image store.
pub const LOCK_BACKGROUND: crate::ui::kit::ImageKey = crate::ui::kit::ImageKey::bundled("fixture/lock-blurred");

/// The fixture's blurred wallpaper: one eighth of the fixture's output, [`LOCK_BLUR`] throughout,
/// premultiplied as the helper's decodes are.
pub fn lock_background() -> crate::decor::Image {
    let (w, h) = (OUTPUT_SIZE.0 as u32 / 8, OUTPUT_SIZE.1 as u32 / 8);
    let mut image = crate::decor::Image::new(w, h);
    for pixel in image.pixels.chunks_exact_mut(4) {
        pixel.copy_from_slice(&LOCK_BLUR.premultiplied_bytes());
    }
    image
}

// ---- audio (CMP.10) -----------------------------------------------------------------------

/// The fixture's sinks: the built-in speakers (the default, 45 %) and the HDMI output of the
/// graphics card.
pub const SPEAKERS: NodeId = NodeId(40);
pub const HDMI: NodeId = NodeId(41);
/// The built-in microphone (the default, 30 %).
pub const MICROPHONE: NodeId = NodeId(42);
/// A stream of Firefox's first window (pid 1000, 80 %), a muted one of an app with its own icon
/// name, and a recording one.
pub const FIREFOX_STREAM: NodeId = NodeId(50);
pub const MUSIC_STREAM: NodeId = NodeId(51);
pub const RECORDER_STREAM: NodeId = NodeId(52);
/// A sink of the USB headset, whose card is off (left over: PipeWire removes such nodes).
pub const HEADSET: NodeId = NodeId(43);
/// The cards: the built-in one, the graphics card's HDMI, and a USB headset switched off.
pub const BUILT_IN: DeviceId = DeviceId(30);
pub const HDMI_CARD: DeviceId = DeviceId(31);
pub const HEADSET_CARD: DeviceId = DeviceId(32);

fn audio_node(id: NodeId, kind: NodeKind, description: &str, volume: f32) -> AudioNode {
    AudioNode {
        id,
        kind,
        name: format!("node.{}", id.0),
        description: description.to_owned(),
        icon_name: None,
        volume,
        mute: false,
        device: None,
        target: None,
        running: true,
        app: None,
    }
}

fn stream_app(name: &str, pids: Vec<u32>) -> StreamApp {
    StreamApp {
        name: name.to_owned(),
        binary: None,
        pids,
        app_id: None,
        media_name: None,
    }
}

fn profile(index: u32, name: &str, description: &str, priority: u32) -> Profile {
    Profile {
        index,
        name: name.to_owned(),
        description: description.to_owned(),
        priority,
        available: Availability::Yes,
    }
}

/// The helper's `audio` domain of the fixture (see the constants).
pub fn audio() -> Vec<Object> {
    let sink = |id, description, volume, device| AudioNode {
        device: Some(device),
        ..audio_node(id, NodeKind::Sink, description, volume)
    };
    let firefox = AudioNode {
        app: Some(stream_app("Firefox", vec![1000])),
        target: Some(SPEAKERS),
        ..audio_node(FIREFOX_STREAM, NodeKind::Playback, "AudioStream", 0.8)
    };
    let music = AudioNode {
        icon_name: Some("multimedia-audio-player".into()),
        mute: true,
        app: Some(stream_app("Music", vec![4321])),
        ..audio_node(MUSIC_STREAM, NodeKind::Playback, "Playback", 0.6)
    };
    let recorder = AudioNode {
        app: Some(stream_app("Recorder", vec![4400])),
        target: Some(MICROPHONE),
        ..audio_node(RECORDER_STREAM, NodeKind::Capture, "Capture", 1.0)
    };
    let off = |index| profile(index, "off", "Off", 0);
    vec![
        Object::AudioNode(sink(SPEAKERS, "Built-in Audio Analog Stereo", 0.45, BUILT_IN)),
        Object::AudioNode(sink(HDMI, "HDMI / DisplayPort", 1.0, HDMI_CARD)),
        Object::AudioNode(sink(HEADSET, "USB Headset", 0.5, HEADSET_CARD)),
        Object::AudioNode(AudioNode {
            device: Some(BUILT_IN),
            ..audio_node(MICROPHONE, NodeKind::Source, "Built-in Audio Microphone", 0.3)
        }),
        Object::AudioNode(firefox),
        Object::AudioNode(music),
        Object::AudioNode(recorder),
        Object::AudioDevice(AudioDevice {
            id: BUILT_IN,
            name: "alsa_card.pci-0000_00_1f.3".into(),
            description: "Built-in Audio".into(),
            icon_name: Some("audio-card-analog-pci".into()),
            profiles: vec![
                profile(
                    1,
                    "output:analog-stereo+input:analog-stereo",
                    "Analog Stereo Duplex",
                    6565,
                ),
                profile(2, "output:analog-stereo", "Analog Stereo Output", 6500),
                off(0),
            ],
            active: 1,
        }),
        Object::AudioDevice(AudioDevice {
            id: HDMI_CARD,
            name: "alsa_card.pci-0000_01_00.1".into(),
            description: "HDMI / DisplayPort".into(),
            icon_name: None,
            profiles: vec![
                profile(3, "output:hdmi-stereo", "Digital Stereo (HDMI) Output", 5900),
                off(0),
            ],
            active: 3,
        }),
        Object::AudioDevice(AudioDevice {
            id: HEADSET_CARD,
            name: "alsa_card.usb-headset".into(),
            description: "USB Headset".into(),
            icon_name: Some("audio-headset".into()),
            profiles: vec![profile(1, "output:analog-stereo", "Analog Stereo Output", 6500), off(0)],
            active: 0,
        }),
        Object::AudioDefaults(AudioDefaults {
            sink: Some(SPEAKERS),
            source: Some(MICROPHONE),
        }),
    ]
}

// ---- the hover preview (CMP.6) -------------------------------------------------------------

/// The stream and the player of the hover preview's scene: mpv, started from the focused
/// Konsole window (pid 1002), plays at 45 %.
pub const PREVIEW_STREAM: skarn_panel_proto::panel::NodeId = skarn_panel_proto::panel::NodeId(71);
pub const PREVIEW_PLAYER: skarn_panel_proto::panel::PlayerId = skarn_panel_proto::panel::PlayerId(7);

/// The preview's stream and player (see [`PREVIEW_STREAM`]), the player's position sampled at
/// monotonic `mono`: a minute into a four-minute track.
pub fn task_media(mono: Duration) -> (skarn_panel_proto::panel::AudioNode, skarn_panel_proto::panel::Player) {
    use skarn_panel_proto::panel::{
        AudioNode, NodeKind, Playback, Player, PlayerCaps, PositionSample, StreamApp, Track,
    };
    let pids = vec![5555, 1002];
    let stream = AudioNode {
        id: PREVIEW_STREAM,
        kind: NodeKind::Playback,
        name: "mpv".into(),
        description: "mpv".into(),
        icon_name: None,
        volume: 0.45,
        mute: false,
        device: None,
        target: None,
        running: true,
        app: Some(StreamApp {
            name: "mpv".into(),
            binary: Some("mpv".into()),
            pids: pids.clone(),
            app_id: None,
            media_name: Some("Aurora.flac".into()),
        }),
    };
    let player = Player {
        id: PREVIEW_PLAYER,
        generation: 1,
        bus_name: "org.mpris.MediaPlayer2.mpv".into(),
        identity: "mpv".into(),
        desktop_entry: None,
        pids,
        status: Playback::Playing,
        loop_status: None,
        shuffle: None,
        can: PlayerCaps::PLAY | PlayerCaps::PAUSE | PlayerCaps::NEXT | PlayerCaps::CONTROL,
        track: Track {
            id: "/mpv/track/1".into(),
            title: "Aurora".into(),
            artists: vec!["The Fixtures".into()],
            album: String::new(),
            length_us: Some(240_000_000),
            art: None,
            art_blurred: None,
        },
        position: PositionSample {
            position_us: 60_000_000,
            rate: 1.0,
            sampled_mono_us: mono.as_micros() as u64,
        },
    };
    (stream, player)
}

/// `model` with the preview's stream and player added, as a later `Done` adds them (kept out of
/// [`model`], whose audio and players domains are the mixer's and the media card's).
pub fn with_task_media(model: &mut PanelModel, mono: Duration) {
    let (stream, player) = task_media(mono);
    model
        .stage(Staged::Upsert(Object::AudioNode(stream)))
        .expect("the fixture stays within the bounds");
    model
        .stage(Staged::Upsert(Object::Player(player)))
        .expect("the fixture stays within the bounds");
    model.apply_done().expect("the fixture applies");
}

// ---- the polkit dialog (CMP.15) ------------------------------------------------------------

/// The fixture's polkit request number.
pub const POLKIT_REQ: u64 = 7;

/// The request the preview's polkit dialog shows (the disks' mount, `polkit.gnome`-style):
/// one identity, or `identities` (at most three: the user, a second user, a group) as
/// polkit offers the members of an administrators' group.
pub fn polkit_request(identities: usize) -> skarn_panel_proto::auth::PolkitRequest {
    use skarn_panel_proto::auth::{Identity, IdentityKind, PolkitRequest};
    let all = [
        Identity {
            kind: IdentityKind::User,
            id: 1000,
            name: LOCK_USER.into(),
        },
        Identity {
            kind: IdentityKind::User,
            id: 1001,
            name: "sam".into(),
        },
        Identity {
            kind: IdentityKind::Group,
            id: 998,
            name: "wheel".into(),
        },
    ];
    PolkitRequest {
        req: POLKIT_REQ,
        action_id: "org.freedesktop.udisks2.filesystem-mount-system".into(),
        message: "Authentication is required to mount the filesystem on /dev/sdb1".into(),
        icon_name: "drive-harddisk".into(),
        details: vec![
            ("polkit.subject-pid".into(), "4242".into()),
            ("polkit.caller-pid".into(), "4242".into()),
            ("vendor".into(), "The udisks Project".into()),
        ],
        identities: all.into_iter().take(identities.clamp(1, 3)).collect(),
    }
}

// ---- the control centre (CMP.11) -----------------------------------------------------------

/// The blurred cover of the fixture's playing player (64 × 64 in the preview).
pub const PLAYER_ART: ImageId = ImageId([0x6a; 16]);
/// The fixture's players: Spotify plays, Firefox is paused.
pub const SPOTIFY: skarn_panel_proto::panel::PlayerId = skarn_panel_proto::panel::PlayerId(60);
pub const FIREFOX_PLAYER: skarn_panel_proto::panel::PlayerId = skarn_panel_proto::panel::PlayerId(61);
/// The fixture's forecast is for this place, and this many hours.
pub const WEATHER_PLACE: &str = "Stockholm";

/// The fixture's weather: Stockholm, 14° and partly cloudy at 14:05 UTC, then 24 hours from
/// 15:00 that pass through each sort of sky.
pub fn weather() -> skarn_panel_proto::panel::Weather {
    use skarn_panel_proto::{
        config::TemperatureUnits,
        panel::{Current, Hour, Weather, WeatherState},
    };
    // 2026-09-27 15:00:00 UTC.
    let first = 1_790_521_200;
    let codes = [2, 3, 3, 61, 63, 80, 95, 3, 45, 2, 1, 0, 0, 1, 2, 3, 71, 73, 85, 51, 53, 2, 1, 0];
    let hourly = codes
        .iter()
        .enumerate()
        .map(|(n, code)| Hour {
            unix_s: first + n as i64 * 3600,
            temperature: 14.0 - 0.4 * n as f32,
            code: *code,
            is_day: !(4..=15).contains(&n),
        })
        .collect();
    Weather {
        state: WeatherState::Ok,
        place: WEATHER_PLACE.into(),
        units: TemperatureUnits::Celsius,
        current: Some(Current {
            temperature: 14.2,
            humidity_percent: 72,
            code: 2,
            is_day: true,
        }),
        today_max: Some(16.0),
        today_min: Some(9.0),
        hourly,
        fetched_unix_s: Some(first - 3300),
        stale: false,
    }
}

/// The fixture's system stats: one dial of each colour (CPU accent, RAM accent, GPU `neutral`,
/// VRAM `negative`).
pub fn stats() -> skarn_panel_proto::panel::Stats {
    use skarn_panel_proto::panel::{GpuStats, GpuVendor, Stats};
    let gib = 1u64 << 30;
    Stats {
        cpu_percent: Some(37.0),
        ram_used: gib * 123 / 10,
        ram_total: gib * 312 / 10,
        gpu: GpuStats::Some {
            name: "RTX 3080".into(),
            util_percent: 72.0,
            vram_used: gib * 94 / 10,
            vram_total: gib * 10,
            vendor: GpuVendor::Nvidia,
        },
        sampled_mono_us: 1,
    }
}

/// The fixture's players (see [`SPOTIFY`]), their positions sampled at monotonic `mono`.
pub fn players(mono: Duration) -> Vec<skarn_panel_proto::panel::Player> {
    use skarn_panel_proto::panel::{LoopStatus, Playback, Player, PlayerCaps, PositionSample, Track};
    let sampled_mono_us = mono.as_micros() as u64;
    vec![
        Player {
            id: FIREFOX_PLAYER,
            generation: 1,
            bus_name: "org.mpris.MediaPlayer2.firefox.instance1".into(),
            identity: "Firefox".into(),
            desktop_entry: None,
            pids: vec![1000],
            status: Playback::Paused,
            loop_status: None,
            shuffle: None,
            can: PlayerCaps::PLAY | PlayerCaps::PAUSE,
            track: Track {
                id: "/firefox/1".into(),
                title: "A video that is paused".into(),
                artists: vec![],
                album: String::new(),
                length_us: None,
                art: None,
                art_blurred: None,
            },
            position: PositionSample {
                position_us: 0,
                rate: 1.0,
                sampled_mono_us,
            },
        },
        Player {
            id: SPOTIFY,
            generation: 1,
            bus_name: "org.mpris.MediaPlayer2.spotify".into(),
            identity: "Spotify".into(),
            desktop_entry: None,
            pids: vec![2000],
            status: Playback::Playing,
            loop_status: Some(LoopStatus::Playlist),
            shuffle: Some(true),
            can: PlayerCaps::all(),
            track: Track {
                id: "/spotify/track/1".into(),
                title: "Aurora".into(),
                artists: vec!["The Fixtures".into(), "Guest".into()],
                album: "Northern Lights".into(),
                length_us: Some(240_000_000),
                art: None,
                art_blurred: Some(PLAYER_ART),
            },
            position: PositionSample {
                position_us: 60_000_000,
                rate: 1.0,
                sampled_mono_us,
            },
        },
    ]
}

/// What logind allows the fixture's machine: everything, hibernate too.
pub fn power_caps() -> skarn_panel_proto::panel::PowerCaps {
    use skarn_panel_proto::panel::{Can, PowerCaps};
    PowerCaps {
        suspend: Can::Yes,
        hibernate: Can::Yes,
        reboot: Can::Yes,
        power_off: Can::Yes,
    }
}

/// The fixture's batteries, in the helper's order: the machine's own being charged, a keyboard,
/// a mouse that is low (`neutral`), a headset nearly empty (`negative`) and a controller that
/// gives no name.
pub fn batteries() -> skarn_panel_proto::panel::Batteries {
    use skarn_panel_proto::panel::{Batteries, Battery, BatteryKind};
    let battery = |name: &str, kind, percent, charging| Battery {
        name: name.to_owned(),
        kind,
        percent,
        charging,
    };
    Batteries {
        devices: vec![
            battery("", BatteryKind::System, 87, true),
            battery("Keychron K2", BatteryKind::Keyboard, 90, false),
            battery("Logitech G309", BatteryKind::Mouse, 18, false),
            battery("WH-1000XM5", BatteryKind::Headset, 8, false),
            battery("", BatteryKind::Controller, 64, false),
        ],
    }
}

/// `model` with the control centre's domains added, as later `Done`s add them (kept out of
/// [`model`], whose players domain is CMP.6's own): the weather, the stats, the two players with
/// their positions sampled at `mono`, what logind allows, and the batteries.
pub fn with_control_centre(model: &mut PanelModel, mono: Duration) {
    let mut stage = |op| model.stage(op).expect("the fixture stays within the bounds");
    stage(Staged::Snapshot(Domain::Weather));
    stage(Staged::Upsert(Object::Weather(weather())));
    stage(Staged::Snapshot(Domain::Stats));
    stage(Staged::Upsert(Object::Stats(stats())));
    stage(Staged::Upsert(Object::PowerCaps(power_caps())));
    stage(Staged::Snapshot(Domain::Batteries));
    stage(Staged::Upsert(Object::Batteries(batteries())));
    for player in players(mono) {
        stage(Staged::Upsert(Object::Player(player)));
    }
    model.apply_done().expect("the fixture applies");
}

// ---- the clipboard manager (CMP.12) -------------------------------------------------------

/// The picture entry's thumbnail, and the colour of the stand-in pixels the scenes define for it.
pub const CLIP_IMAGE: ImageId = ImageId([0xc1; 16]);
pub const CLIP_IMAGE_COLOUR: Rgba = Rgba::rgb(0x2e, 0x86, 0xab);
/// The thumbnail of the photo in the files entry.
pub const CLIP_FILE_THUMB: ImageId = ImageId([0xc2; 16]);
pub const CLIP_FILE_THUMB_COLOUR: Rgba = Rgba::rgb(0xd8, 0xa4, 0x5a);

/// The fixture's history, oldest first (ids 1 to 6): a link, a colour, three files and two more
/// left out, a picture, some code and a word.
pub fn clipboard_entries() -> Vec<ClipEntry> {
    let entry = |id: u64, kind: ClipKind, search: &str, source: Option<&str>| ClipEntry {
        id: ClipId(id),
        kind,
        search_text: search.to_owned(),
        copied_unix_ms: UNIX_MS - (7 - id as i64) * 60_000,
        source_app: source.map(str::to_owned),
    };
    let file = |name: &str, dir: &str, icon: &str, exists: bool, thumb: Option<ImageId>| FileItem {
        name: name.to_owned(),
        path: format!("{dir}/{name}"),
        icon: IconRef::Name(icon.to_owned()),
        exists,
        thumb,
    };
    let dir = "/home/user/Documents/Projects/Skarn/design/drafts";
    vec![
        entry(
            1,
            ClipKind::Link {
                url: "https://docs.rs/smithay/0.7.0/smithay/wayland/selection/index.html".into(),
            },
            "https://docs.rs/smithay/0.7.0/smithay/wayland/selection/index.html",
            Some("firefox"),
        ),
        entry(
            2,
            ClipKind::Color {
                rgba: [0x3a, 0x5f, 0x8c, 0xff],
                text: "#3a5f8c".into(),
            },
            "#3a5f8c",
            None,
        ),
        entry(
            3,
            ClipKind::Files {
                items: vec![
                    file("Report Q3.pdf", dir, "application-pdf", true, None),
                    file("photo.jpg", dir, "image-jpeg", true, Some(CLIP_FILE_THUMB)),
                    file("old-notes.txt", dir, "text-plain", false, None),
                ],
                more: 2,
            },
            &format!("report q3.pdf {dir}/report q3.pdf photo.jpg {dir}/photo.jpg old-notes.txt {dir}/old-notes.txt")
                .to_lowercase(),
            Some("org.kde.dolphin"),
        ),
        entry(
            4,
            ClipKind::Image {
                thumb: Some(CLIP_IMAGE),
                width: 1920,
                height: 1080,
                mime: "image/png".into(),
                bytes: 2_202_009,
            },
            "",
            None,
        ),
        entry(
            5,
            ClipKind::Text {
                preview: "fn main() {\n    let clipboard = history.newest();\n    println!(\"{clipboard:?}\");\n}\n"
                    .into(),
                bytes: 84,
            },
            "fn main() {\n    let clipboard = history.newest();\n    println!(\"{clipboard:?}\");\n}\n",
            Some("org.kde.konsole"),
        ),
        entry(
            6,
            ClipKind::Text {
                preview: "alpha".into(),
                bytes: 5,
            },
            "alpha",
            Some("firefox"),
        ),
    ]
}

/// `model` with the fixture's clipboard history added, as a later `Done` adds it (kept out of
/// [`model`], whose domains are the components' own).
pub fn with_clipboard(model: &mut PanelModel) {
    let mut stage = |op| model.stage(op).expect("the fixture stays within the bounds");
    stage(Staged::Snapshot(Domain::Clipboard));
    for entry in clipboard_entries() {
        stage(Staged::Upsert(Object::ClipEntry(entry)));
    }
    model.apply_done().expect("the fixture applies");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_control_centres_fixture_fits_the_bounds_and_the_cards() {
        use skarn_panel_proto::panel::Validate;
        let mut model = model();
        with_control_centre(&mut model, Duration::from_secs(10));
        assert!(weather().validate().is_ok() && stats().validate().is_ok());
        assert_eq!(model.players().count(), 2);
        assert_eq!(model.weather().map(|weather| weather.hourly.len()), Some(24));
        assert!(model.power_caps().is_some() && model.stats().is_some());
    }

    #[test]
    fn the_fixture_model_holds_the_desks_apps() {
        let model = model();
        let desk = desk();
        for window in &desk.windows {
            assert!(
                model.app(&AppId(window.app_id.clone())).is_some(),
                "{} is in the catalogue",
                window.app_id
            );
        }
        assert!(model.domain(Domain::Apps).synced);
        let tray: Vec<ItemId> = model.tray_items().map(|item| item.id).collect();
        assert_eq!(tray, [TRAY_NETWORK, TRAY_UPDATES, TRAY_CHAT]);
    }

    #[test]
    fn the_fixture_tray_menu_is_three_levels_within_the_bounds() {
        use skarn_panel_proto::panel::Validate;
        let tree = tray_menu();
        assert!(tree.validate().is_ok());
        let wifi = &tree.root.children[1];
        assert!(wifi.children[3].submenu && !wifi.children[3].children.is_empty());
    }

    #[test]
    fn the_fixture_wallpapers_are_listed_with_the_current_one() {
        let model = model();
        assert_eq!(model.wallpapers().count(), WALLPAPERS.len());
        let current = model.prefs().and_then(|prefs| prefs.wallpaper.clone());
        assert_eq!(current, Some(format!("{WALLPAPER_FOLDER}/Nature/Forest.png")));
        assert_eq!(model.wallpaper_folder().map(|folder| folder.count), Some(6));
    }

    #[test]
    fn the_fixture_clock_is_the_scenes_instant() {
        let local = wall(Duration::ZERO).local();
        assert_eq!(local.format("%Y-%m-%d %H:%M:%S").to_string(), "2026-09-27 14:05:10");
    }
}
