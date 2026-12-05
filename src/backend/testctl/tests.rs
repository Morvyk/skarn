//! The test control socket's wire, line cutting, output specs, key lookups, readback geometry and
//! encoding, and the socket file. Serving it needs a headless Skarn on a GPU: the end-to-end
//! harness (S1.TEST.6) drives that.

use std::os::unix::{fs::PermissionsExt, net::UnixStream};

use super::*;

fn parse(line: &str) -> Result<TestLine, (Option<u64>, TestError)> {
    parse_line(line.as_bytes())
}

fn request(line: &str) -> TestRequest {
    match parse(line) {
        Ok(line) => line.request,
        Err((_, err)) => panic!("{line}: {err}"),
    }
}

fn refused(line: &str) -> (Option<u64>, TestError) {
    match parse(line) {
        Ok(parsed) => panic!("{line} was accepted as {parsed:?}"),
        Err(err) => err,
    }
}

#[test]
fn every_verb_parses() {
    assert_eq!(
        parse(r#"{"id":1,"verb":"ping"}"#).unwrap(),
        TestLine {
            id: 1,
            request: TestRequest::Ping
        }
    );
    assert_eq!(
        request(r#"{"id":2,"verb":"output-add","name":"HEADLESS-2","width":1920,"height":1080}"#),
        TestRequest::OutputAdd {
            name: "HEADLESS-2".into(),
            width: 1920,
            height: 1080,
            refresh_mhz: 60_000,
            hdr: false,
        }
    );
    assert_eq!(
        request(r#"{"id":2,"verb":"output-add","name":"H","width":800,"height":600,"refresh_mhz":144000,"hdr":true}"#),
        TestRequest::OutputAdd {
            name: "H".into(),
            width: 800,
            height: 600,
            refresh_mhz: 144_000,
            hdr: true,
        }
    );
    assert_eq!(
        request(r#"{"id":3,"verb":"output-remove","output":"HEADLESS-9"}"#),
        TestRequest::OutputRemove {
            output: "HEADLESS-9".into()
        }
    );
    assert_eq!(
        request(r#"{"id":4,"verb":"readback","output":"HEADLESS-1","path":"/tmp/a.png"}"#),
        TestRequest::Readback {
            output: "HEADLESS-1".into(),
            path: "/tmp/a.png".into(),
            rect: None,
        }
    );
    assert_eq!(
        request(
            r#"{"id":4,"verb":"readback","output":"HEADLESS-1","path":"/tmp/a.png","rect":{"x":0,"y":1300,"width":2560,"height":140}}"#
        ),
        TestRequest::Readback {
            output: "HEADLESS-1".into(),
            path: "/tmp/a.png".into(),
            rect: Some(LogicalRect {
                x: 0,
                y: 1300,
                width: 2560,
                height: 140
            }),
        }
    );
    assert_eq!(
        request(r#"{"id":5,"verb":"frame-counters","output":"HEADLESS-1"}"#),
        TestRequest::FrameCounters {
            output: "HEADLESS-1".into()
        }
    );
    assert_eq!(
        request(r#"{"id":6,"verb":"wait-idle"}"#),
        TestRequest::WaitIdle {
            quiet_frames: 3,
            timeout_ms: 5_000
        }
    );
    assert_eq!(
        request(r#"{"id":6,"verb":"wait-idle","quiet_frames":10,"timeout_ms":250}"#),
        TestRequest::WaitIdle {
            quiet_frames: 10,
            timeout_ms: 250
        }
    );
    assert_eq!(
        request(r#"{"id":7,"verb":"pointer-move","x":10.5,"y":-3}"#),
        TestRequest::PointerMove { x: 10.5, y: -3.0 }
    );
    for (state, parsed) in [
        ("pressed", PressState::Pressed),
        ("released", PressState::Released),
        ("tap", PressState::Tap),
    ] {
        assert_eq!(
            request(&format!(
                r#"{{"id":8,"verb":"pointer-button","button":272,"state":"{state}"}}"#
            )),
            TestRequest::PointerButton {
                button: 272,
                state: parsed
            }
        );
        assert_eq!(
            request(&format!(r#"{{"id":9,"verb":"key","keycode":16,"state":"{state}"}}"#)),
            TestRequest::Key {
                keycode: 16,
                state: parsed
            }
        );
    }
    assert_eq!(
        request(r#"{"id":10,"verb":"axis"}"#),
        TestRequest::Axis {
            vertical: 0.0,
            horizontal: 0.0,
            v120: None
        }
    );
    assert_eq!(
        request(r#"{"id":10,"verb":"axis","vertical":15,"horizontal":-2.5,"v120":120}"#),
        TestRequest::Axis {
            vertical: 15.0,
            horizontal: -2.5,
            v120: Some(120)
        }
    );
    assert_eq!(
        request(r#"{"id":11,"verb":"keysym","name":"q"}"#),
        TestRequest::Keysym {
            name: "q".into(),
            mods: Vec::new(),
            state: PressState::Tap
        }
    );
    assert_eq!(
        request(r#"{"id":11,"verb":"keysym","name":"F2","mods":["super","ctrl","alt","shift"],"state":"pressed"}"#),
        TestRequest::Keysym {
            name: "F2".into(),
            mods: vec![Modifier::Super, Modifier::Ctrl, Modifier::Alt, Modifier::Shift],
            state: PressState::Pressed
        }
    );
    assert_eq!(
        request(r#"{"id":12,"verb":"type","text":"Hello, world!\n"}"#),
        TestRequest::Type {
            text: "Hello, world!\n".into()
        }
    );
    // Ids span u64; unknown fields are ignored.
    assert_eq!(
        parse(r#"{"id":18446744073709551615,"verb":"ping","extra":[1,2]}"#)
            .unwrap()
            .id,
        u64::MAX
    );
}

#[test]
fn bad_lines_are_bad_requests_with_their_id_when_they_have_one() {
    for (line, id) in [
        ("", None),
        ("not json", None),
        ("[1,2]", None),
        ("42", None),
        ("\"ping\"", None),
        (r#"{"verb":"ping"}"#, None),
        (r#"{"id":-1,"verb":"ping"}"#, None),
        (r#"{"id":1.5,"verb":"ping"}"#, None),
        (r#"{"id":"1","verb":"ping"}"#, None),
        (r#"{"id":1}"#, Some(1)),
        (r#"{"id":2,"verb":"frobnicate"}"#, Some(2)),
        (r#"{"id":3,"verb":"PING"}"#, Some(3)),
        (r#"{"id":4,"verb":"output-remove"}"#, Some(4)),
        (
            r#"{"id":5,"verb":"output-add","name":"A","width":"wide","height":1}"#,
            Some(5),
        ),
        (r#"{"id":6,"verb":"key","keycode":16}"#, Some(6)),
        (r#"{"id":7,"verb":"key","keycode":16,"state":"down"}"#, Some(7)),
        (r#"{"id":8,"verb":"keysym","name":"a","mods":["hyper"]}"#, Some(8)),
        (r#"{"id":9,"verb":"pointer-move","x":1}"#, Some(9)),
        (
            r#"{"id":10,"verb":"readback","output":"A","path":"/a","rect":{"x":0}}"#,
            Some(10),
        ),
        (r#"{"id":11,"verb":"wait-idle","quiet_frames":-1}"#, Some(11)),
        (r#"{"id":12,"verb":"type"}"#, Some(12)),
        (
            r#"{"id":13,"verb":"pointer-button","button":272,"state":"tap"} trailing"#,
            None,
        ),
    ] {
        let (got, err) = refused(line);
        assert_eq!(got, id, "{line}");
        assert_eq!(err.code, ErrorCode::BadRequest, "{line}: {err}");
    }
    // The unknown verb is named in the message.
    assert!(refused(r#"{"id":2,"verb":"frobnicate"}"#)
        .1
        .message
        .contains("frobnicate"));
}

/// A13: `unix_ms` or `offset_ms` (both refused together, neither is the system's clock), with
/// `utc_offset_s` and `frozen`.
#[test]
fn set_wall_clock_parses_into_an_override() {
    let clock = |line: &str| match request(line) {
        TestRequest::SetWallClock(WallClockSet(set)) => set,
        other => panic!("{line} parsed as {other:?}"),
    };
    assert_eq!(clock(r#"{"id":1,"verb":"set-wall-clock"}"#), None, "the system's clock");
    assert_eq!(
        clock(r#"{"id":2,"verb":"set-wall-clock","unix_ms":1790517910000}"#),
        Some(WallClockOverride {
            base: OverrideBase::Absolute {
                unix_ms: 1_790_517_910_000
            },
            utc_offset_s: 0,
            frozen: false,
        })
    );
    assert_eq!(
        clock(r#"{"id":3,"verb":"set-wall-clock","offset_ms":-65000,"utc_offset_s":-18000,"frozen":true}"#),
        Some(WallClockOverride {
            base: OverrideBase::Offset { ms: -65_000 },
            utc_offset_s: -18_000,
            frozen: true,
        })
    );
    assert_eq!(
        clock(r#"{"id":4,"verb":"set-wall-clock","unix_ms":0,"utc_offset_s":3600,"extra":1}"#),
        Some(WallClockOverride {
            base: OverrideBase::Absolute { unix_ms: 0 },
            utc_offset_s: 3600,
            frozen: false,
        })
    );
    for (line, what) in [
        (
            r#"{"id":5,"verb":"set-wall-clock","unix_ms":1,"offset_ms":2}"#,
            "not both",
        ),
        (r#"{"id":5,"verb":"set-wall-clock","frozen":true}"#, "need"),
        (r#"{"id":5,"verb":"set-wall-clock","utc_offset_s":0}"#, "need"),
        (
            r#"{"id":5,"verb":"set-wall-clock","unix_ms":9223372036854775807}"#,
            "out of range",
        ),
        (
            r#"{"id":5,"verb":"set-wall-clock","offset_ms":0,"utc_offset_s":86400}"#,
            "out of range",
        ),
        (r#"{"id":5,"verb":"set-wall-clock","unix_ms":1.5}"#, "i64"),
        (
            r#"{"id":5,"verb":"set-wall-clock","offset_ms":0,"frozen":"yes"}"#,
            "bool",
        ),
    ] {
        let (id, err) = refused(line);
        assert_eq!(id, Some(5), "{line}");
        assert_eq!(err.code, ErrorCode::BadRequest, "{line}: {err}");
        assert!(err.message.contains(what), "{line}: {err}");
    }
}

/// DMG.1: `damage-stats` takes an optional `reset`.
#[test]
fn damage_stats_parses_with_and_without_reset() {
    assert_eq!(
        request(r#"{"id":1,"verb":"damage-stats"}"#),
        TestRequest::DamageStats { reset: false }
    );
    assert_eq!(
        request(r#"{"id":1,"verb":"damage-stats","reset":true}"#),
        TestRequest::DamageStats { reset: true }
    );
    assert!(parse_line(br#"{"id":1,"verb":"damage-stats","reset":"yes"}"#).is_err());
}

/// EFX.13: `effects-state` takes an optional `reset`.
#[test]
fn effects_state_parses_with_and_without_reset() {
    assert_eq!(
        request(r#"{"id":1,"verb":"effects-state"}"#),
        TestRequest::EffectsState { reset: false }
    );
    assert_eq!(
        request(r#"{"id":1,"verb":"effects-state","reset":true}"#),
        TestRequest::EffectsState { reset: true }
    );
    assert!(parse_line(br#"{"id":1,"verb":"effects-state","reset":1}"#).is_err());
}

/// The keys of a JSON object, sorted.
fn keys(value: &Value) -> Vec<&str> {
    let mut keys: Vec<&str> = value.as_object().expect("an object").keys().map(String::as_str).collect();
    keys.sort_unstable();
    keys
}

/// EFX.13: the `effects-state` reply's schema, which `e2e/src/testctl.rs` decodes.
#[test]
fn the_effects_state_reply_has_the_documented_keys() {
    use crate::effects::{context::BlurContext, stats::EffectsState};
    let mut outputs = std::collections::BTreeMap::new();
    outputs.insert("HEADLESS-1".to_string(), BlurContext::<crate::render::blur::BlurImages>::new().snapshot());
    let reply = serde_json::to_value(EffectsState {
        generation: 1,
        eval: Default::default(),
        outputs,
    })
    .unwrap();
    assert_eq!(keys(&reply), ["eval", "generation", "outputs"]);
    assert_eq!(keys(&reply["eval"]), ["layer", "panel", "skipped", "window"]);
    assert_eq!(
        keys(&reply["outputs"]["HEADLESS-1"]),
        [
            "allocated_bytes",
            "backdrops",
            "budget_deferred",
            "cache_hits",
            "failures",
            "generation",
            "gpu",
            "job_pixels",
            "jobs",
            "list",
            "planned_jobs",
            "pool_hits",
            "pool_misses",
            "pooled",
            "reasons",
            "refusals",
            "timing",
        ]
    );
    assert_eq!(keys(&reply["outputs"]["HEADLESS-1"]["gpu"]), ["chains", "last_ns", "max_ns", "total_ns"]);
}

/// EFX.13: `damage-stats` is extended additively: every key DMG.1 wrote is still there, and the
/// `scissored_*` objects gain `backdrop` and `blur`.
#[test]
fn the_damage_stats_reply_keeps_its_keys_and_gains_the_blur_passes() {
    let reply = serde_json::to_value(crate::backend::damage::DamageStats::default()).unwrap();
    assert_eq!(
        keys(&reply),
        [
            "bounds",
            "cursor_plane_frames",
            "damage_px_last",
            "damage_px_max",
            "damage_px_total",
            "empty_frames",
            "frames_rendered",
            "frames_submitted",
            "last_rects",
            "output_px",
            "plane_only_frames",
            "primary_frames",
            "renders",
            "scanout_frames",
            "scissored_last",
            "scissored_px_max",
            "scissored_total",
            "wakeups",
        ]
    );
    for scissored in ["scissored_total", "scissored_last"] {
        assert_eq!(
            keys(&reply[scissored]),
            ["backdrop", "blur", "clear", "shadow", "solid", "texture", "total"]
        );
    }
}

/// A13: `panel-layout` names its output, `panel-stats` takes nothing.
#[test]
fn the_panel_verbs_parse() {
    assert_eq!(
        request(r#"{"id":1,"verb":"panel-layout","output":"HEADLESS-1"}"#),
        TestRequest::PanelLayout {
            output: "HEADLESS-1".into()
        }
    );
    assert_eq!(request(r#"{"id":2,"verb":"panel-stats"}"#), TestRequest::PanelStats);
    assert_eq!(request(r#"{"id":2,"verb":"dialog"}"#), TestRequest::Dialog);
    assert_eq!(
        request(r#"{"id":2,"verb":"panel-stats","extra":1}"#),
        TestRequest::PanelStats
    );
    for line in [
        r#"{"id":3,"verb":"panel-layout"}"#,
        r#"{"id":3,"verb":"panel-layout","output":1}"#,
        r#"{"id":3,"verb":"panel_layout","output":"A"}"#,
        r#"{"id":3,"verb":"panel-status"}"#,
        r#"{"id":3,"verb":"panel-state"}"#,
    ] {
        let (id, err) = refused(line);
        assert_eq!(id, Some(3), "{line}");
        assert_eq!(err.code, ErrorCode::BadRequest, "{line}: {err}");
    }
}

#[test]
fn replies_are_one_json_line() {
    let ok = reply_line(Some(1), Ok(json!({"version": "0.1.0", "headless": true})));
    assert!(ok.ends_with('\n') && ok.matches('\n').count() == 1);
    let value: Value = serde_json::from_str(&ok).unwrap();
    assert_eq!(value, json!({"id": 1, "ok": {"version": "0.1.0", "headless": true}}));

    let error = reply_line(
        Some(3),
        Err(TestError::new(
            ErrorCode::NoSuchOutput,
            "no headless output named HEADLESS-9",
        )),
    );
    let value: Value = serde_json::from_str(&error).unwrap();
    assert_eq!(
        value,
        json!({"id": 3, "error": {"code": "no-such-output", "message": "no headless output named HEADLESS-9"}})
    );
    let anonymous: Value = serde_json::from_str(&reply_line(None, Err(TestError::bad_request("x\ny")))).unwrap();
    assert_eq!(anonymous["id"], Value::Null);
    assert_eq!(anonymous["error"]["message"], "x\ny");

    let codes = [
        (ErrorCode::BadRequest, "bad-request"),
        (ErrorCode::NoSuchOutput, "no-such-output"),
        (ErrorCode::OutputExists, "output-exists"),
        (ErrorCode::InvalidSpec, "invalid-spec"),
        (ErrorCode::PathNotAbsolute, "path-not-absolute"),
        (ErrorCode::Io, "io"),
        (ErrorCode::Busy, "busy"),
        (ErrorCode::Timeout, "timeout"),
        (ErrorCode::NoKeysym, "no-keysym"),
        (ErrorCode::NoPanel, "no-panel"),
        (ErrorCode::NoDialog, "no-dialog"),
        (ErrorCode::Unsupported, "unsupported"),
    ];
    for (code, name) in codes {
        assert_eq!(code.as_str(), name);
    }
}

#[test]
fn lines_are_cut_at_newlines() {
    let mut lines = Lines::default();
    lines.extend(b"{\"id\":1,");
    assert_eq!(lines.next_line(), Ok(None));
    lines.extend(b"\"verb\":\"ping\"}\n{\"id\":2}\n\n{\"id");
    assert_eq!(lines.next_line(), Ok(Some(b"{\"id\":1,\"verb\":\"ping\"}".to_vec())));
    assert_eq!(lines.next_line(), Ok(Some(b"{\"id\":2}".to_vec())));
    assert_eq!(lines.next_line(), Ok(Some(Vec::new())));
    assert_eq!(lines.next_line(), Ok(None));
    lines.extend(b"\":3}\n");
    assert_eq!(lines.next_line(), Ok(Some(b"{\"id\":3}".to_vec())));
    assert_eq!(lines.next_line(), Ok(None));
}

#[test]
fn lines_are_capped_at_64_kib() {
    // Exactly the limit is a line.
    let mut lines = Lines::default();
    lines.extend(&vec![b'x'; MAX_LINE]);
    assert_eq!(lines.next_line(), Ok(None));
    lines.extend(b"\n");
    assert_eq!(lines.next_line().unwrap().unwrap().len(), MAX_LINE);

    // One byte more is refused before its newline comes.
    let mut lines = Lines::default();
    lines.extend(&vec![b'x'; MAX_LINE + 1]);
    assert_eq!(lines.next_line(), Err(LineTooLong));

    // And when it comes in one read with the newline, after a good line.
    let mut lines = Lines::default();
    let mut bytes = b"{\"id\":1,\"verb\":\"ping\"}\n".to_vec();
    bytes.extend(vec![b' '; MAX_LINE + 1]);
    bytes.extend(b"\n");
    lines.extend(&bytes);
    assert!(lines.next_line().unwrap().is_some());
    assert_eq!(lines.next_line(), Err(LineTooLong));

    // Many short lines in one read are fine, whatever their total.
    let mut lines = Lines::default();
    for _ in 0..10_000 {
        lines.extend(b"{\"id\":1,\"verb\":\"ping\"}\n");
    }
    let mut count = 0;
    while let Some(line) = lines.next_line().unwrap() {
        assert!(parse_line(&line).is_ok());
        count += 1;
    }
    assert_eq!(count, 10_000);
}

#[test]
fn output_specs_are_checked() {
    assert_eq!(
        output_spec("HEADLESS-2", 1920, 1080, 60_000, true),
        Ok(HeadlessOutputSpec {
            name: "HEADLESS-2".into(),
            width: 1920,
            height: 1080,
            refresh_mhz: 60_000,
            hdr: true,
            extra_modes: Vec::new(),
            gpu: crate::backend::headless::HeadlessGpu::Composing,
        })
    );
    assert!(output_spec("A", 64, 16384, 1_000, false).is_ok());
    assert!(output_spec("A", 16384, 64, 500_000, false).is_ok());
    for (name, width, height, refresh) in [
        ("", 800, 600, 60_000),
        ("A B", 800, 600, 60_000),
        ("A_1", 800, 600, 60_000),
        (&*"N".repeat(33), 800, 600, 60_000),
        ("A", 63, 600, 60_000),
        ("A", 800, 16385, 60_000),
        ("A", -800, 600, 60_000),
        ("A", 800, 600, 999),
        ("A", 800, 600, 500_001),
        ("A", 800, 600, 0),
    ] {
        let err = output_spec(name, width, height, refresh, false).unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidSpec, "{name} {width}x{height}@{refresh}");
    }
}

#[test]
fn output_errors_have_their_codes() {
    assert_eq!(
        output_error(HeadlessOutputError::Exists("A".into())).code,
        ErrorCode::OutputExists
    );
    assert_eq!(
        output_error(HeadlessOutputError::NoSuchOutput("A".into())).code,
        ErrorCode::NoSuchOutput
    );
    assert_eq!(no_such_output("B").message, "no headless output named B");
}

#[test]
fn keys_are_looked_up_by_name_and_character() {
    assert_eq!(keysym_named("q"), Some(Keysym::new(keysyms::KEY_q)));
    assert_eq!(keysym_named("Q"), Some(Keysym::new(keysyms::KEY_Q)));
    assert_eq!(keysym_named("Return"), Some(Keysym::new(keysyms::KEY_Return)));
    assert_eq!(keysym_named("return"), Some(Keysym::new(keysyms::KEY_Return)));
    assert_eq!(keysym_named("F2"), Some(Keysym::new(keysyms::KEY_F2)));
    assert_eq!(
        keysym_named("XF86AudioMute"),
        Some(Keysym::new(keysyms::KEY_XF86AudioMute))
    );
    assert_eq!(keysym_named("NoSuchKey"), None);
    assert_eq!(keysym_named(""), None);

    assert_eq!(keysym_for_char('a'), Some(Keysym::new(keysyms::KEY_a)));
    assert_eq!(keysym_for_char('A'), Some(Keysym::new(keysyms::KEY_A)));
    assert_eq!(keysym_for_char(' '), Some(Keysym::new(keysyms::KEY_space)));
    assert_eq!(keysym_for_char('!'), Some(Keysym::new(keysyms::KEY_exclam)));
    assert_eq!(keysym_for_char('\n'), Some(Keysym::new(keysyms::KEY_Return)));
    assert_eq!(keysym_for_char('\t'), Some(Keysym::new(keysyms::KEY_Tab)));
    assert_eq!(keysym_for_char('é'), Some(Keysym::new(keysyms::KEY_eacute)));
    assert!(keysym_for_char('€').is_some());

    assert_eq!(evdev_key(16), Ok(Keycode::new(24)));
    assert_eq!(evdev_key(0x2ff), Ok(Keycode::new(0x2ff + 8)));
    assert_eq!(evdev_key(0x300).unwrap_err().code, ErrorCode::BadRequest);
    assert_eq!(evdev_key(u32::MAX).unwrap_err().code, ErrorCode::BadRequest);
}

#[test]
fn scrolls_become_axis_frames() {
    assert!(axis_frame(0, 15.0, 0.0, Some(120)).is_ok());
    assert!(axis_frame(0, 0.0, -3.0, None).is_ok());
    for (vertical, horizontal) in [(f64::NAN, 0.0), (0.0, f64::INFINITY), (f64::NEG_INFINITY, 1.0)] {
        assert_eq!(
            axis_frame(0, vertical, horizontal, None).unwrap_err().code,
            ErrorCode::BadRequest
        );
    }
}

const ALL_TRANSFORMS: [Transform; 8] = [
    Transform::Normal,
    Transform::_90,
    Transform::_180,
    Transform::_270,
    Transform::Flipped,
    Transform::Flipped90,
    Transform::Flipped180,
    Transform::Flipped270,
];

#[test]
fn readback_rectangles_are_logical_and_scaled() {
    let buffer: Size<i32, Physical> = (3840, 2160).into();
    // The whole output.
    let whole = Orientation::new(buffer, Transform::Normal, 1.5, None).unwrap();
    assert_eq!(whole.rect, Rectangle::from_size(buffer));
    assert_eq!(whole.region, Rectangle::new((0, 0).into(), (3840, 2160).into()));

    // 04 §4.3's example: the bottom strip of a 3840x2160 output at scale 1.5.
    let strip = Orientation::new(
        buffer,
        Transform::Normal,
        1.5,
        Some(LogicalRect {
            x: 0,
            y: 1300,
            width: 2560,
            height: 140,
        }),
    )
    .unwrap();
    assert_eq!(strip.rect, Rectangle::new((0, 1950).into(), (3840, 210).into()));
    assert_eq!(strip.region, Rectangle::new((0, 1950).into(), (3840, 210).into()));

    for bad in [
        LogicalRect {
            x: 0,
            y: 0,
            width: 0,
            height: 10,
        },
        LogicalRect {
            x: -1,
            y: 0,
            width: 10,
            height: 10,
        },
        LogicalRect {
            x: 2551,
            y: 0,
            width: 10,
            height: 10,
        },
        LogicalRect {
            x: 0,
            y: 1400,
            width: 10,
            height: 41,
        },
        LogicalRect {
            x: i32::MAX,
            y: 0,
            width: i32::MAX,
            height: 1,
        },
    ] {
        let err = Orientation::new(buffer, Transform::Normal, 1.5, Some(bad)).unwrap_err();
        assert_eq!(err.code, ErrorCode::BadRequest, "{bad:?}");
    }
}

#[test]
fn a_rotated_output_reads_back_upright() {
    // A 4x2 target shown rotated by 90°: the screen is 2 wide and 4 tall. The renderer draws
    // the screen's top-left corner into the target's bottom-left one and its top edge up the
    // target's left column (as read back from real frames of every transform: a pointer near
    // the top-left corner reads back the same, upright, whatever the transform).
    let orientation = Orientation::new((4, 2).into(), Transform::_90, 1.0, None).unwrap();
    assert_eq!(orientation.screen, (2, 4).into());
    assert_eq!(orientation.source_pixel(0, 0), (0, 1));
    assert_eq!(orientation.source_pixel(1, 0), (0, 0));
    assert_eq!(orientation.source_pixel(0, 1), (1, 1));
    assert_eq!(orientation.source_pixel(1, 3), (3, 0));
    // 270°: the top-left corner is the target's top-right one, the top edge goes down.
    let orientation = Orientation::new((4, 2).into(), Transform::_270, 1.0, None).unwrap();
    assert_eq!(orientation.source_pixel(0, 0), (3, 0));
    assert_eq!(orientation.source_pixel(1, 0), (3, 1));
    // Flipped and rotated by 90°: the target is the screen transposed.
    let orientation = Orientation::new((4, 2).into(), Transform::Flipped90, 1.0, None).unwrap();
    assert_eq!(orientation.source_pixel(0, 0), (0, 0));
    assert_eq!(orientation.source_pixel(1, 0), (0, 1));
    assert_eq!(orientation.source_pixel(0, 1), (1, 0));
    // By 270°: transposed the other way, the top-left corner at the bottom-right one.
    let orientation = Orientation::new((4, 2).into(), Transform::Flipped270, 1.0, None).unwrap();
    assert_eq!(orientation.source_pixel(0, 0), (3, 1));
    assert_eq!(orientation.source_pixel(1, 0), (3, 0));
    assert_eq!(orientation.source_pixel(0, 3), (0, 1));
    // Upside down, and mirrored.
    let orientation = Orientation::new((4, 2).into(), Transform::_180, 1.0, None).unwrap();
    assert_eq!(orientation.source_pixel(0, 0), (3, 1));
    let orientation = Orientation::new((4, 2).into(), Transform::Flipped, 1.0, None).unwrap();
    assert_eq!(orientation.source_pixel(0, 0), (3, 0));
    let orientation = Orientation::new((4, 2).into(), Transform::Flipped180, 1.0, None).unwrap();
    assert_eq!(orientation.source_pixel(0, 0), (0, 1));
}

#[test]
fn every_transform_maps_the_rectangle_onto_its_region() {
    let buffer: Size<i32, Physical> = (12, 7).into();
    for transform in ALL_TRANSFORMS {
        let screen = transform.transform_size(buffer);
        let rects = [
            None,
            Some(LogicalRect {
                x: 1,
                y: 2,
                width: 3,
                height: 4,
            }),
            Some(LogicalRect {
                x: screen.w - 2,
                y: screen.h - 1,
                width: 2,
                height: 1,
            }),
        ];
        for rect in rects {
            let orientation = Orientation::new(buffer, transform, 1.0, rect).unwrap();
            let region = orientation.region.size;
            assert_eq!(
                (region.w * region.h),
                orientation.rect.size.w * orientation.rect.size.h,
                "{transform:?} {rect:?}"
            );
            let mut seen = std::collections::HashSet::new();
            for y in 0..orientation.rect.size.h {
                for x in 0..orientation.rect.size.w {
                    let (column, row) = orientation.source_pixel(x, y);
                    assert!(
                        (0..region.w).contains(&column) && (0..region.h).contains(&row),
                        "{transform:?} {rect:?}: ({x}, {y}) -> ({column}, {row}) outside {region:?}"
                    );
                    assert!(seen.insert((column, row)), "{transform:?}: two pixels read one texel");
                }
            }
        }
    }
}

/// Decodes a PNG: its info and its samples.
fn decode(bytes: &[u8]) -> (png::Info<'static>, Vec<u8>) {
    let mut reader = png::Decoder::new(std::io::Cursor::new(bytes)).read_info().unwrap();
    let mut buf = vec![0; reader.output_buffer_size().unwrap()];
    let frame = reader.next_frame(&mut buf).unwrap();
    buf.truncate(frame.buffer_size());
    (reader.info().clone(), buf)
}

#[test]
fn sdr_readbacks_are_8_bit_srgb_rgb() {
    // 3x2 pixels, B, G, R, A (Argb8888): each pixel's red is its index, green 100, blue 200.
    let data: Vec<u8> = (0..6u8).flat_map(|i| [200, 100, i, 255]).collect();
    let orientation = Orientation::new((3, 2).into(), Transform::Normal, 1.0, None).unwrap();
    let mut out = Vec::new();
    let pixels = CopiedPixels {
        data: data.clone(),
        format: Fourcc::Argb8888,
    };
    assert_eq!(
        encode_readback(&pixels, &orientation, &mut out),
        Ok((3, 2, Encoding::Srgb8))
    );
    let (info, samples) = decode(&out);
    assert_eq!((info.width, info.height), (3, 2));
    assert_eq!(info.color_type, png::ColorType::Rgb);
    assert_eq!(info.bit_depth, png::BitDepth::Eight);
    assert!(info.srgb.is_some());
    assert!(info.coding_independent_code_points.is_none());
    let expected: Vec<u8> = (0..6u8).flat_map(|i| [i, 100, 200]).collect();
    assert_eq!(samples, expected);

    // R, G, B, A (Abgr8888), a rectangle of it.
    let data: Vec<u8> = (0..6u8).flat_map(|i| [i, 100, 200, 255]).collect();
    let orientation = Orientation::new(
        (3, 2).into(),
        Transform::Normal,
        1.0,
        Some(LogicalRect {
            x: 1,
            y: 1,
            width: 2,
            height: 1,
        }),
    )
    .unwrap();
    // The copy holds only the region: pixels 4 and 5.
    let pixels = CopiedPixels {
        data: data[16..24].to_vec(),
        format: Fourcc::Abgr8888,
    };
    let mut out = Vec::new();
    assert_eq!(
        encode_readback(&pixels, &orientation, &mut out),
        Ok((2, 1, Encoding::Srgb8))
    );
    assert_eq!(decode(&out).1, vec![4, 100, 200, 5, 100, 200]);

    // Rotated: the 3x2 target is a 2x3 screen.
    let data: Vec<u8> = (0..6u8).flat_map(|i| [i, 0, 0, 255]).collect();
    let orientation = Orientation::new((3, 2).into(), Transform::_90, 1.0, None).unwrap();
    let pixels = CopiedPixels {
        data,
        format: Fourcc::Abgr8888,
    };
    let mut out = Vec::new();
    assert_eq!(
        encode_readback(&pixels, &orientation, &mut out),
        Ok((2, 3, Encoding::Srgb8))
    );
    let reds: Vec<u8> = decode(&out).1.chunks(3).map(|pixel| pixel[0]).collect();
    // Target (column, row) = (y, 1 - x): index row * 3 + column.
    assert_eq!(reds, vec![3, 0, 4, 1, 5, 2]);
}

#[test]
fn hdr_readbacks_are_16_bit_pq_with_cicp() {
    let half = |value: u16| value.to_le_bytes();
    // 1.0, 0.5, 0.0 (and alpha 1.0); then out of range: 2.0, -1.0, NaN.
    let (one, point_five, zero, two, minus_one, nan) = (0x3c00, 0x3800, 0x0000, 0x4000, 0xbc00, 0x7e00);
    let data: Vec<u8> = [[one, point_five, zero, one], [two, minus_one, nan, one]]
        .iter()
        .flat_map(|pixel| pixel.iter().flat_map(|&channel| half(channel)))
        .collect();
    let orientation = Orientation::new((2, 1).into(), Transform::Normal, 1.0, None).unwrap();
    let pixels = CopiedPixels {
        data,
        format: Fourcc::Abgr16161616f,
    };
    let mut out = Vec::new();
    assert_eq!(
        encode_readback(&pixels, &orientation, &mut out),
        Ok((2, 1, Encoding::Pq16))
    );
    let (info, samples) = decode(&out);
    assert_eq!(info.bit_depth, png::BitDepth::Sixteen);
    assert_eq!(info.color_type, png::ColorType::Rgb);
    let cicp = info.coding_independent_code_points.unwrap();
    assert_eq!(
        (
            cicp.color_primaries,
            cicp.transfer_function,
            cicp.matrix_coefficients,
            cicp.is_video_full_range_image
        ),
        (9, 16, 0, true)
    );
    let values: Vec<u16> = samples
        .chunks(2)
        .map(|sample| u16::from_be_bytes([sample[0], sample[1]]))
        .collect();
    assert_eq!(values, vec![65535, 32768, 0, 65535, 0, 0]);
    assert_eq!(Encoding::Pq16.as_str(), "pq16");
    assert_eq!(Encoding::Srgb8.as_str(), "srgb8");
}

#[test]
fn readbacks_of_the_wrong_size_or_format_are_refused() {
    let orientation = Orientation::new((2, 2).into(), Transform::Normal, 1.0, None).unwrap();
    let short = CopiedPixels {
        data: vec![0; 15],
        format: Fourcc::Argb8888,
    };
    assert!(encode_readback(&short, &orientation, Vec::new()).is_err());
    let odd = CopiedPixels {
        data: vec![0; 16],
        format: Fourcc::Rgb565,
    };
    assert!(encode_readback(&odd, &orientation, Vec::new()).is_err());
}

#[test]
fn half_floats_decode() {
    assert_eq!(f16_to_f32(0x0000), 0.0);
    assert_eq!(f16_to_f32(0x3c00), 1.0);
    assert_eq!(f16_to_f32(0xc000), -2.0);
    assert_eq!(f16_to_f32(0x3555), 0.333_251_95);
    assert_eq!(f16_to_f32(0x7bff), 65504.0);
    assert_eq!(f16_to_f32(0x0001), 2f32.powi(-24));
    assert_eq!(f16_to_f32(0x7c00), f32::INFINITY);
    assert!(f16_to_f32(0x7e00).is_nan());
}

#[test]
fn readbacks_write_their_file() {
    let dir = std::env::temp_dir().join(format!("sk-testctl-png-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir(&dir).unwrap();
    let orientation = Orientation::new((1, 1).into(), Transform::Normal, 1.0, None).unwrap();
    let pixels = CopiedPixels {
        data: vec![1, 2, 3, 255],
        format: Fourcc::Xrgb8888,
    };
    let path = dir.join("a.png");
    assert_eq!(
        write_readback(&pixels, &orientation, &path),
        Ok(json!({"width": 1, "height": 1, "encoding": "srgb8"}))
    );
    assert_eq!(decode(&std::fs::read(&path).unwrap()).1, vec![3, 2, 1]);
    let err = write_readback(&pixels, &orientation, &dir.join("missing/a.png")).unwrap_err();
    assert_eq!(err.code, ErrorCode::Io);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A fresh private directory, removed when dropped.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Dir {
        let dir = std::env::temp_dir().join(format!("sk-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        Dir(dir)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn the_socket_is_0600_and_unlinked_when_dropped() {
    let dir = Dir::new("testctl-bind");
    let path = dir.0.join("test.sock");
    let (listener, file) = bind_socket(&path).unwrap();
    let metadata = std::fs::symlink_metadata(&path).unwrap();
    assert_eq!(metadata.permissions().mode() & 0o7777, 0o600);
    let _client = UnixStream::connect(&path).unwrap();
    assert!(listener.accept().is_ok());
    drop(listener);
    drop(file);
    assert!(!path.exists());

    assert!(bind_socket(Path::new("relative.sock")).is_err());
    assert!(bind_socket(&dir.0.join("x".repeat(120))).is_err());
}

#[test]
fn a_live_socket_is_refused_and_a_stale_one_replaced() {
    let dir = Dir::new("testctl-stale");
    let path = dir.0.join("test.sock");
    // Left behind by a listener that went away: bound, with nobody listening. (Not a listener
    // of this test's own, dropped: a child another test forks holds a copy of every socket of
    // the process until it execs, and that listener would listen on in it for a moment.)
    let gone = rustix::net::socket_with(AddressFamily::UNIX, SocketType::STREAM, SocketFlags::CLOEXEC, None).unwrap();
    rustix::net::bind(&gone, &SocketAddrUnix::new(&path).unwrap()).unwrap();
    drop(gone);
    assert!(path.exists());
    let (listener, file) = bind_socket(&path).unwrap();
    let _client = UnixStream::connect(&path).unwrap();
    assert!(listener.accept().is_ok());

    // A second Skarn on the same path finds the first one listening.
    assert!(bind_socket(&path).unwrap_err().contains("listens"));
    assert!(path.exists());

    // A socket that replaced ours is not unlinked with ours.
    std::fs::remove_file(&path).unwrap();
    let other = UnixListener::bind(&path).unwrap();
    drop(file);
    assert!(path.exists());
    drop(other);
    drop(listener);
}

/*
 * The panel's verbs (A13), on the whole compositor without a GPU
 */

mod panel {
    use std::{rc::Rc, time::Duration};

    use skarn_panel_proto::{
        common::Unavailable,
        panel::{Domain, Service, ServiceState},
    };

    use super::*;
    use crate::{
        config::Config,
        input::seat_tests::Harness,
        panel::{
            host::{
                tests::{bar_button_rect, Shared, TestSource, TestSurface, FIELD},
                AnchorState, Band, Place, SurfaceSpec,
            },
            testkit::{Options, PanelHarness, OUT},
        },
        ui::kit::time::Tick,
    };

    /// A panel harness with the host's test source standing in, its wallpaper blank so the only
    /// anchors are the bar's and those of what a test opens.
    fn harness() -> Option<(PanelHarness, Rc<TestSource>)> {
        let source = Rc::new(TestSource::default());
        let mut h = PanelHarness::with(Options {
            stand_in: Some(Box::new(Shared(source.clone()))),
            ..Options::default()
        })?;
        if let Some(wallpaper) = h.state.panel.host.wallpaper(OUT) {
            source.set(wallpaper, TestSurface::Blank);
            h.state.panel.host.invalidate(wallpaper);
        }
        Some((h, source))
    }

    fn json_rect(rect: Rectangle<i32, Logical>) -> Value {
        json!({ "x": rect.loc.x, "y": rect.loc.y, "width": rect.size.w, "height": rect.size.h })
    }

    #[test]
    fn the_panel_verbs_answer_no_panel_with_the_panel_off() {
        let Some(mut harness) = Harness::new() else {
            return;
        };
        harness.add_output(OUT, (1280, 720), (0, 0));
        assert!(!harness.state.panel.enabled);
        let err = harness.state.testctl_panel_layout(OUT).unwrap_err();
        assert_eq!(err.code, ErrorCode::NoPanel, "{err}");
        let err = harness.state.testctl_panel_stats().unwrap_err();
        assert_eq!(err.code, ErrorCode::NoPanel, "{err}");
        // Switched on, and off again by a reload.
        let mut on = Config::without_panel();
        on.general.panel = true;
        harness.state.apply_panel_config(&Config::without_panel(), &on);
        harness.dispatch();
        assert!(harness.state.testctl_panel_layout(OUT).is_ok());
        assert!(harness.state.testctl_panel_stats().is_ok());
        harness.state.apply_panel_config(&on, &Config::without_panel());
        harness.dispatch();
        assert_eq!(
            harness.state.testctl_panel_layout(OUT).unwrap_err().code,
            ErrorCode::NoPanel
        );
        assert_eq!(
            harness.state.testctl_panel_stats().unwrap_err().code,
            ErrorCode::NoPanel
        );
    }

    /// 04 §2.2's shape: the bar (the card of the default floating bar, 8 px in from the sides and
    /// the bottom), the anchors back to front, the popups and toasts named by their surface's
    /// anchor, and the lock with `internal` false until CMP.14.
    #[test]
    fn panel_layout_has_04s_shape() {
        let Some((mut h, source)) = harness() else {
            return;
        };
        let layout = h.state.testctl_panel_layout(OUT).unwrap();
        let buttons: Vec<Value> = (0..3)
            .map(|n| {
                let button = bar_button_rect(n);
                let at = Rectangle::new((8 + button.loc.x, 666 + button.loc.y).into(), button.size);
                json!({ "key": format!("button:{n}"), "rect": json_rect(at), "state": [] })
            })
            .collect();
        assert_eq!(
            layout,
            json!({
                "bar": {"x": 8, "y": 666, "width": 1264, "height": 46},
                "bar_visibility": "shown",
                "bar_flat": false,
                "anchors": buttons,
                "popups": [],
                "toasts": [],
                "lock": {"phase": "unlocked", "internal": false},
            })
        );

        // A popup and a toast: listed by their surfaces' anchors' keys, the popup's field with
        // its label, the owner's states by name.
        let now: Duration = h.state.clock.now().into();
        let popup = h
            .state
            .panel
            .host
            .open(SurfaceSpec::new(Band::Popup, OUT, Place::Centred), now);
        source.set(popup, TestSurface::Popup);
        let toast = h
            .state
            .panel
            .host
            .open(SurfaceSpec::new(Band::Toast, OUT, Place::Centred), now);
        source.set(toast, TestSurface::Tooltip);
        source.mark(
            "button:1",
            AnchorState {
                open: true,
                selected: true,
                ..AnchorState::default()
            },
        );
        let bar = h.state.panel.host.bar(OUT).unwrap();
        h.state.panel.host.invalidate(bar);
        let layout = h.state.testctl_panel_layout(OUT).unwrap();
        let host = &h.state.panel.host;
        let (popup_rect, toast_rect) = (host.rect(popup).unwrap(), host.rect(toast).unwrap());
        let field = host.widget_rect(popup, FIELD).unwrap();
        assert_eq!(
            layout["popups"],
            json!([{ "kind": "popup", "rect": json_rect(popup_rect) }])
        );
        assert_eq!(
            layout["toasts"],
            json!([{ "kind": "tooltip", "rect": json_rect(toast_rect) }])
        );
        let anchors = layout["anchors"].as_array().unwrap();
        let keys: Vec<&str> = anchors.iter().map(|anchor| anchor["key"].as_str().unwrap()).collect();
        assert_eq!(
            keys,
            ["button:0", "button:1", "button:2", "tooltip", "popup", "popup:field"]
        );
        assert_eq!(anchors[1]["state"], json!(["open", "selected"]));
        assert_eq!(
            anchors[5],
            json!({ "key": "popup:field", "rect": json_rect(field), "label": "text", "state": [] })
        );
        assert!(anchors[4].get("label").is_none(), "no label key without text");

        // An output the compositor does not have.
        let err = h.state.testctl_panel_layout("OUT-9").unwrap_err();
        assert_eq!(err.code, ErrorCode::NoSuchOutput, "{err}");
    }

    /// `panel-stats` answers the counters KIT.7 and CORE.2 moved, the image store's contents
    /// and both helpers' states from `panel_status()`.
    #[test]
    fn panel_stats_returns_the_counters_as_they_moved() {
        let Some((mut h, _source)) = harness() else {
            return;
        };
        // Nothing paints without a GPU: `panel-layout` lays the bar out, as a paint would.
        h.state.testctl_panel_layout(OUT).unwrap();
        let before = h.state.testctl_panel_stats().unwrap();
        assert_eq!(before["enabled"], true);
        // The bar was laid out, and the handshakes went over the link.
        assert!(before["layouts"].as_u64().unwrap() > 0, "{before}");
        assert!(
            before["helpers"]["panel"]["packets_in"].as_u64().unwrap() > 0,
            "{before}"
        );
        assert!(
            before["helpers"]["panel"]["packets_out"].as_u64().unwrap() > 0,
            "{before}"
        );
        let images = h.state.decorations.images().stats();
        assert_eq!(
            before["images"],
            json!({ "count": images.count, "bytes": images.bytes })
        );

        // The helpers as panel_status() sees them: attached, past their hellos, every service
        // ready under 04's names.
        let panel = &before["helpers"]["panel"];
        assert_eq!(panel["state"], "running");
        assert_eq!(panel["restarts"], 0);
        assert!(panel["version"].is_string(), "{panel}");
        assert_eq!(panel["services"]["notifications"], "owned");
        assert_eq!(panel["services"]["status-notifier-watcher"], "owned");
        assert_eq!(panel["services"]["pipewire"], "ok");
        assert_eq!(panel["services"]["logind"], "ok");
        assert_eq!(panel["services"]["weather"], "ok");
        assert_eq!(panel["services"].as_object().unwrap().len(), 15);
        assert_eq!(panel["domains"].as_object().unwrap().len(), Domain::ALL.len());
        assert_eq!(
            panel["domains"]["apps"],
            json!({ "synced": false, "stale": false, "objects": 0 })
        );
        let auth = &before["helpers"]["auth"];
        assert_eq!(auth["state"], "running");
        assert_eq!(
            auth["services"],
            json!({ "pam": "ready", "polkit-agent": "registered" })
        );

        // A wall-clock tick is a timer wake-up; a snapshot and its `Done` are packets in and a
        // synced domain.
        let mono: Duration = h.state.clock.now().into();
        let tick = Tick {
            now: h.state.panel.clock.now(mono),
            stepped: false,
        };
        h.state.panel_wall_tick(tick);
        h.helper.snapshot(Domain::Apps, []);
        h.helper.done();
        h.turn_until("the apps' snapshot", |state| {
            state.testctl_panel_stats().unwrap()["helpers"]["panel"]["domains"]["apps"]["synced"] == true
        });
        let after = h.state.testctl_panel_stats().unwrap();
        let delta = |path: &[&str]| {
            let at = |value: &Value| path.iter().fold(value, |value, key| &value[*key]).as_u64().unwrap();
            at(&after) - at(&before)
        };
        assert_eq!(delta(&["timer_wakeups"]), 1);
        assert!(delta(&["helpers", "panel", "packets_in"]) >= 2, "{after}");
        // What the verb answers is CFG.1's struct, whole.
        let back: crate::panel::stats::PanelStats = serde_json::from_value(after).unwrap();
        assert_eq!(back.timer_wakeups, h.state.panel.stats.timer_wakeups);
    }

    #[test]
    fn service_states_have_04s_names() {
        let ready = ServiceState::Ready;
        assert_eq!(service_value(Service::Notifications, &ready), "owned");
        assert_eq!(service_value(Service::TrayWatcher, &ready), "owned");
        assert_eq!(service_value(Service::Polkit, &ready), "registered");
        assert_eq!(service_value(Service::Pam, &ready), "ready");
        assert_eq!(service_value(Service::Weather, &ready), "ok");
        assert_eq!(service_value(Service::Weather, &ServiceState::Disabled), "off");
        assert_eq!(service_value(Service::Weather, &ServiceState::Starting), "starting");
        let taken = |owner_pid, owner: Option<&str>| ServiceState::Taken {
            owner_pid,
            owner: owner.map(str::to_owned),
        };
        assert_eq!(
            service_value(Service::Notifications, &taken(Some(7), Some("qs"))),
            "taken:qs"
        );
        assert_eq!(service_value(Service::Notifications, &taken(Some(7), None)), "taken:7");
        assert_eq!(
            service_value(Service::Notifications, &taken(None, None)),
            "taken:unknown"
        );
        let unavailable = ServiceState::Unavailable {
            reason: Unavailable::NoPipeWire,
            detail: "no socket".into(),
        };
        assert_eq!(service_value(Service::Audio, &unavailable), "unavailable:no-pipewire");
        assert_eq!(service_name(Service::Audio), "pipewire");
        assert_eq!(service_name(Service::TrayWatcher), "status-notifier-watcher");
        assert_eq!(service_name(Service::Polkit), "polkit-agent");
    }
}
