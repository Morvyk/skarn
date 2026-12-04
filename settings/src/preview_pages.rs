//! `SKARN_SETTINGS_PREVIEW=<dir> cargo test -p skarn-settings --features ui preview_pages -- --ignored`
//! renders every page with a fixture compositor state to `<dir>/<page>.png`, for looking at the
//! layout without a display.
use crate::app::{App, Message};
use crate::Options;
use iced_test::simulator::Simulator;
use skarn_ipc::{
    model::{HdrInfo, Mode, Output, Power, Rect, VrrInfo},
    request::{OutputSettings, OutputSettingsReply},
};

const CONFIG: &str = "# fixture\n[general]\ncursor_theme = \"breeze_cursors\"\n\n[outputs.\"DP-1\"]\nmode = \"3840x2160@240.000\"\nscale = 1.5\nhdr = \"on\"\nvrr = \"auto\"\n";

fn output(
    name: &str,
    make: &str,
    model: &str,
    x: i32,
    modes: &[(i32, i32, u32)],
    scale: f64,
    hdr: bool,
) -> OutputSettings {
    let modes: Vec<Mode> = modes
        .iter()
        .enumerate()
        .map(|(i, (w, h, r))| Mode {
            width: *w,
            height: *h,
            refresh_mhz: *r,
            preferred: i == 0,
        })
        .collect();
    let mode = modes[0];
    OutputSettings {
        name: name.into(),
        current: Some(Output {
            name: name.into(),
            make: make.into(),
            model: model.into(),
            scale,
            logical: Rect {
                x,
                y: 0,
                width: (f64::from(mode.width) / scale) as i32,
                height: (f64::from(mode.height) / scale) as i32,
            },
            mode: Some(mode),
            modes: modes.clone(),
            power: Power::On,
            hdr: HdrInfo {
                active: hdr,
                ..Default::default()
            },
            vrr: VrrInfo::default(),
            ..Default::default()
        }),
        modes,
        hdr_capable: Some(hdr),
        vrr_capable: Some(true),
        edid_max_luminance: hdr.then_some(1015.0),
        ..Default::default()
    }
}

#[test]
#[ignore]
fn preview_pages() {
    let Ok(out) = std::env::var("SKARN_SETTINGS_PREVIEW") else {
        return;
    };
    let out = std::path::PathBuf::from(out);
    std::fs::create_dir_all(&out).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, CONFIG).unwrap();
    let mut app = App::open(Options {
        config: path.clone(),
        socket: None,
        offline: true,
        validator: "never-run".into(),
    })
    .unwrap();
    let _ = app.update(Message::LiveSnapshot(Ok(crate::live::Snapshot {
        binds: vec![],
        pointing_devices: vec![],
        config: skarn_ipc::model::ConfigInfo {
            path: path.to_string_lossy().into_owned(),
            ..Default::default()
        },
        outputs: OutputSettingsReply {
            outputs: vec![
                output(
                    "DP-1",
                    "ASUS",
                    "PG32UCDM",
                    0,
                    &[
                        (3840, 2160, 240_000),
                        (3840, 2160, 120_000),
                        (2560, 1440, 144_000),
                        (1920, 1080, 60_000),
                    ],
                    1.5,
                    true,
                ),
                output(
                    "HDMI-A-1",
                    "Dell",
                    "U2720Q",
                    2560,
                    &[(2560, 1440, 60_000), (1920, 1080, 60_000)],
                    1.0,
                    false,
                ),
            ],
            ..Default::default()
        },
        pointer_output: None,
    })));
    let _ = app.update(Message::OutputSelect("DP-1".into()));
    let pages: Vec<String> = std::env::var("SKARN_SETTINGS_PREVIEW_PAGES")
        .map(|p| p.split(',').map(str::to_owned).collect())
        .unwrap_or_else(|_| {
            skarn_settings::schema::PAGES
                .iter()
                .map(|p| (*p).to_owned())
                .collect()
        });
    let height: f32 = std::env::var("SKARN_SETTINGS_PREVIEW_HEIGHT")
        .ok()
        .and_then(|h| h.parse().ok())
        .unwrap_or(900.0);
    for page in pages {
        app.model.page = page.clone();
        let theme = app.theme();
        let mut ui = Simulator::with_size(
            iced::Settings::default(),
            (1100.0, height),
            crate::view::view(&app),
        );
        let snapshot = ui.snapshot(&theme).unwrap();
        let file = out.join(page.replace(['&', ' '], "_").to_lowercase());
        let _ = std::fs::remove_file(file.with_extension("png"));
        snapshot.matches_image(&file).unwrap();
    }
}
