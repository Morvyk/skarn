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
    App, AppId, Domain, IconRef, ImageId, Launch, MainCategories, NotifAction, NotifId, Notification, Object, Prefs,
    RichText, Span, Urgency,
};

use super::{
    core::model::{PanelModel, Staged},
    desk::{DeskView, OutputFacts},
};
use crate::ui::kit::{rect, time::WallTime};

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
        }],
        focused_output: Some(OUTPUT.to_owned()),
        locked: false,
    }
}

/// An app of the catalogue.
fn app(id: &str, name: &str) -> App {
    App {
        id: AppId(id.into()),
        name: name.into(),
        generic_name: String::new(),
        comment: String::new(),
        keywords: Vec::new(),
        icon: IconRef::Name(id.into()),
        categories: MainCategories::empty(),
        startup_wm_class: None,
        launch: Launch::Exec {
            argv: vec![id.into()],
            cwd: None,
            terminal: false,
        },
        actions: Vec::new(),
        path: format!("/usr/share/applications/{id}.desktop"),
    }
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
    // Notifications and Do Not Disturb (CMP.9).
    stage(Staged::Snapshot(Domain::Notifications));
    for notification in notifications() {
        stage(Staged::Upsert(Object::Notification(notification)));
    }
    stage(Staged::Snapshot(Domain::Prefs));
    stage(Staged::Upsert(Object::Prefs(Prefs::default())));
    model.apply_done().expect("the fixture applies");
    model
}

#[cfg(test)]
mod tests {
    use super::*;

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
    }

    #[test]
    fn the_fixture_clock_is_the_scenes_instant() {
        let local = wall(Duration::ZERO).local();
        assert_eq!(local.format("%Y-%m-%d %H:%M:%S").to_string(), "2026-09-27 14:05:10");
    }
}
