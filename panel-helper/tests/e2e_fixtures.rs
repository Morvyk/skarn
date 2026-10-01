//! The end-to-end fixtures (`e2e/fixtures/`, 04 §2.6.2) as the helper reads them: the desktop
//! entries through the launcher's catalogue, the icons, cover art and wallpaper through its
//! decoder. A fixture the helper would drop or misread would make a panel scenario fail for the
//! wrong reason, so they are checked here, where the reading code is.

use std::path::{Path, PathBuf};
use std::time::Duration;

use skarn_panel_helper::images::{self, Fit, Input, Limits};
use skarn_panel_helper::services::apps::{self, AppsEnv};
use skarn_panel_proto::panel::{AppId, IconRef, Launch, MainCategories};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../e2e/fixtures")
}

/// The catalogue of the fixture entries alone, in the C locale, with no program in `PATH` (so
/// `TryExec` finds nothing).
fn scan() -> apps::Scan {
    apps::scan(&AppsEnv {
        dirs: vec![fixtures().join("applications")],
        desktops: vec!["KDE".into()],
        locale: None,
        path: Vec::new(),
        rescan_delay: Duration::ZERO,
    })
}

fn argv(launch: &Launch) -> (&[String], bool) {
    match launch {
        Launch::Exec { argv, terminal, .. } => (argv, *terminal),
        Launch::Dbus { .. } => panic!("no fixture is D-Bus activatable"),
    }
}

/// Every shown entry loads, the `NoDisplay` and `TryExec` ones are left out without an error,
/// and each runs a harness program by name.
#[test]
fn the_desktop_entries_load() {
    let scan = scan();
    assert!(scan.dropped.is_empty(), "{:?}", scan.dropped);
    let ids: Vec<&str> = scan.apps.keys().map(|id| id.0.as_str()).collect();
    assert_eq!(ids, ["firefox", "fixture-app", "fixture-terminal", "org.kde.konsole"]);

    let app = &scan.apps[&AppId("fixture-app".into())];
    assert_eq!(app.name, "Fixture App");
    assert_eq!(app.icon, IconRef::Name("fixture-app".into()));
    assert_eq!(app.categories, MainCategories::UTILITY);
    assert_eq!(app.startup_wm_class.as_deref(), Some("fixture-app"));
    assert_eq!(
        argv(&app.launch),
        (
            &["e2e-solid-window", "--app-id", "fixture-app"].map(String::from)[..],
            false
        )
    );
    let actions: Vec<&str> = app.actions.iter().map(|action| action.name.as_str()).collect();
    assert_eq!(actions, ["New Window", "New Green Window"]);

    // The ids of the preview's model (src/panel/fixtures.rs).
    let firefox = &scan.apps[&AppId("firefox".into())];
    let actions: Vec<(&str, &str)> = firefox
        .actions
        .iter()
        .map(|action| (action.id.as_str(), action.name.as_str()))
        .collect();
    assert_eq!(
        actions,
        [
            ("new-window", "New Window"),
            ("new-private-window", "New Private Window")
        ]
    );
    assert_eq!(firefox.categories, MainCategories::NETWORK);
    let konsole = &scan.apps[&AppId("org.kde.konsole".into())];
    assert_eq!(konsole.categories, MainCategories::SYSTEM | MainCategories::UTILITY);
    assert_eq!(konsole.actions[0].id, "NewTab");

    let terminal = &scan.apps[&AppId("fixture-terminal".into())];
    assert_eq!(
        argv(&terminal.launch),
        (&["e2e-probe", "outputs"].map(String::from)[..], true)
    );

    let programs = ["e2e-solid-window", "e2e-probe"];
    for app in scan.apps.values() {
        for launch in std::iter::once(&app.launch).chain(app.actions.iter().map(|action| &action.launch)) {
            let program = argv(launch).0[0].as_str();
            assert!(programs.contains(&program), "{}: {program}", app.id.0);
        }
    }
}

/// The `TryExec` entry comes back once its program is in `PATH`: it is left out for that alone.
#[test]
fn the_try_exec_entry_needs_its_program() {
    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join("skarn-e2e-no-such-program");
    std::fs::write(&program, "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&program, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let scan = apps::scan(&AppsEnv {
        dirs: vec![fixtures().join("applications")],
        desktops: Vec::new(),
        locale: None,
        path: vec![dir.path().to_owned()],
        rescan_delay: Duration::ZERO,
    });
    assert!(scan.apps.contains_key(&AppId("fixture-missing".into())));
    assert!(!scan.apps.contains_key(&AppId("fixture-hidden".into())));
}

fn decode(path: &Path, limits: &Limits) -> images::Pixels {
    let bytes = std::fs::read(path).unwrap_or_else(|err| panic!("{}: {err}", path.display()));
    images::decode(Input::Encoded(&bytes), Fit::square(4096), limits)
        .unwrap_or_else(|err| panic!("{}: {err:?}", path.display()))
}

/// The B, G, R, A bytes of the pixel at (`x`, `y`).
fn pixel(pixels: &images::Pixels, x: u32, y: u32) -> [u8; 4] {
    let at = (y * pixels.stride() + x * 4) as usize;
    pixels.bytes()[at..at + 4].try_into().unwrap()
}

#[test]
fn the_icons_art_and_wallpaper_decode() {
    let icons = fixtures().join("icons/hicolor");
    for size in [16, 22, 48] {
        for name in ["fixture-app", "fixture-tray"] {
            let icon = decode(&icons.join(format!("{size}x{size}/apps/{name}.png")), &Limits::ICON);
            assert_eq!((icon.width(), icon.height()), (size, size), "{name}");
            // A transparent margin around an opaque square.
            assert_eq!(pixel(&icon, 0, 0)[3], 0, "{name}");
            assert_eq!(pixel(&icon, size / 2, size / 2)[3], 255, "{name}");
        }
    }

    let cover = decode(&fixtures().join("art/cover.png"), &Limits::PICTURE);
    assert_eq!((cover.width(), cover.height()), (64, 64));
    assert_eq!(pixel(&cover, 0, 0), [240, 240, 240, 255]);
    assert_eq!(pixel(&cover, 8, 0), [30, 30, 30, 255]);
    assert_eq!(pixel(&cover, 8, 8), [240, 240, 240, 255]);

    let wallpaper = decode(&fixtures().join("wallpapers/yellow.jpg"), &Limits::WALLPAPER);
    assert_eq!((wallpaper.width(), wallpaper.height()), (64, 36));
    let [b, g, r, a] = pixel(&wallpaper, 32, 18);
    assert!(
        b < 16 && g.abs_diff(200) < 8 && r > 245 && a == 255,
        "{:?}",
        [b, g, r, a]
    );
}
