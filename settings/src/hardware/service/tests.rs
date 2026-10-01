use super::*;
use std::os::unix::fs::PermissionsExt;

fn fixture() -> (tempfile::TempDir, Service) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("class/backlight/test-panel")).unwrap();
    for (name, value) in [
        ("brightness", "120\n"),
        ("actual_brightness", "118\n"),
        ("max_brightness", "240\n"),
    ] {
        fs::write(root.join("class/backlight/test-panel").join(name), value).unwrap();
    }
    fs::create_dir_all(root.join("class/drm/card0-eDP-1")).unwrap();
    std::os::unix::fs::symlink(
        root.join("class/drm/card0-eDP-1"),
        root.join("class/backlight/test-panel/device"),
    )
    .unwrap();
    fs::write(root.join("identity"), "DEL:Fixture:123").unwrap();
    fs::write(root.join("value"), "80").unwrap();
    let script = root.join("fake-ddcutil");
    fs::write(&script, r#"#!/bin/sh
cd -- "$(dirname -- "$0")" || exit 1
printf '%s\n' "$*" >> calls
case "$*" in
  'detect --terse'*) printf 'Display 1\n  I2C bus: /dev/i2c-17\n  Monitor: %s\n  DRM connector: card1-DP-2\n' "$(cat identity)";;
  '--bus 17 getvcp 10 --terse') printf 'VCP 10 C %s 200\n' "$(cat value)";;
  '--bus 17 setvcp 10 '*) printf '%s' "$5" > value;;
  *) exit 9;;
esac
"#).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    let service = Service::new(root.into(), script, Duration::from_secs(1));
    (dir, service)
}

#[test]
fn fixture_devices_use_their_real_ranges_and_fixed_commands() {
    let (dir, mut service) = fixture();
    let devices = service.handle(Request::Discover).unwrap().devices;
    assert_eq!(devices.len(), 2);
    let panel = devices.iter().find(|d| d.kind == "backlight").unwrap();
    assert_eq!(
        (panel.current, panel.actual, panel.maximum),
        (Some(120), Some(118), Some(240))
    );
    assert_eq!(panel.connector.as_deref(), Some("eDP-1"));
    let ddc = devices.iter().find(|d| d.kind == "ddc").unwrap();
    assert_eq!(ddc.connector.as_deref(), Some("DP-2"));
    assert_eq!(ddc.maximum, Some(200));
    let set = service
        .handle(Request::Set {
            token: ddc.token.clone(),
            percent: 25.0,
        })
        .unwrap();
    assert_eq!(set.devices[0].actual, Some(50));
    assert!(set.devices[0].error.is_none(), "{:?}", set.devices[0]);
    let set = service
        .handle(Request::Set {
            token: panel.token.clone(),
            percent: 5.0,
        })
        .unwrap();
    assert_eq!(set.devices[0].current, Some(12));
    assert!(fs::read_to_string(dir.path().join("calls"))
        .unwrap()
        .contains("--bus 17 setvcp 10 50"));
}

#[test]
fn stale_identity_and_arbitrary_paths_cannot_write_a_device() {
    let (dir, mut service) = fixture();
    let devices = service.handle(Request::Discover).unwrap().devices;
    let ddc = devices.iter().find(|d| d.kind == "ddc").unwrap();
    fs::write(dir.path().join("identity"), "DEL:Different:456").unwrap();
    let set = service
        .handle(Request::Set {
            token: ddc.token.clone(),
            percent: 25.0,
        })
        .unwrap();
    assert!(set.devices[0]
        .error
        .as_ref()
        .unwrap()
        .contains("identity changed"));
    assert_eq!(fs::read_to_string(dir.path().join("value")).unwrap(), "80");
    assert!(service
        .handle(Request::Set {
            token: "/sys/class/backlight/test/brightness".into(),
            percent: 10.0
        })
        .is_err());
    assert!(service
        .handle(Request::Set {
            token: ddc.token.clone(),
            percent: f64::NAN
        })
        .is_err());
    service.handle(Request::Discover).unwrap();
    assert!(service
        .handle(Request::Read {
            token: ddc.token.clone()
        })
        .is_err());
}

#[test]
fn unavailable_ddc_does_not_hide_backlight_and_write_errors_are_visible() {
    let (dir, mut service) = fixture();
    service.ddc = dir.path().join("missing-program");
    let reply = service.handle(Request::Discover).unwrap();
    assert_eq!(reply.devices.len(), 1);
    assert!(reply.warning.as_ref().unwrap().contains("DDC/CI"));
    let token = reply.devices[0].token.clone();
    let file = dir.path().join("class/backlight/test-panel/brightness");
    fs::remove_file(&file).unwrap();
    fs::create_dir(&file).unwrap();
    let reply = service
        .handle(Request::Set {
            token,
            percent: 40.0,
        })
        .unwrap();
    assert!(reply.devices[0]
        .error
        .as_ref()
        .unwrap()
        .contains("Cannot set backlight"));
}

#[test]
fn commands_time_out_and_bad_vcp_responses_are_rejected() {
    let (dir, mut service) = fixture();
    fs::write(&service.ddc, "#!/bin/sh\nexec sleep 30\n").unwrap();
    service.timeout = Duration::from_millis(30);
    let start = std::time::Instant::now();
    let reply = service.handle(Request::Discover).unwrap();
    assert!(reply.warning.as_ref().unwrap().contains("timed out"));
    assert!(start.elapsed() < Duration::from_secs(2));
    assert_eq!(reply.devices.len(), 1);
    assert!(parse_vcp("VCP 10 C 50 0").is_err());
    assert!(parse_vcp("VCP 10 ERR").is_err());
    assert!(parse_detect("Invalid display\n I2C bus: /dev/i2c-17\n Monitor: bad").is_empty());
    assert!(dir.path().exists());
}
