//! The action syntax shared by `[binds]` and the IPC (02 §9.1, contract A1, A2): every action of
//! 00 §1.4 in each of its written forms, in TOML and in JSON; the bind values of Skarn's config;
//! the spellings that are gone; `bindable`, `pointer_only` and the class of every action.

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use serde_json::{Value, json};
use skarn_ipc::action::*;
use skarn_ipc::bind::{BindFlags, BindValue};
use skarn_ipc::class::Class;
use skarn_ipc::model::Rect;

const W: &str = "Qb3kPz0f8uA1wX9cYt6eLm2nR5sH7jDv";

#[derive(Deserialize)]
struct TomlAction {
    a: Action,
}

#[derive(Deserialize)]
struct TomlBinds {
    binds: BTreeMap<String, BindValue>,
}

fn from_toml(value: &str) -> Result<Action, String> {
    toml::from_str::<TomlAction>(&format!("a = {value}\n"))
        .map(|w| w.a)
        .map_err(|err| err.to_string())
}

fn from_json(value: &str) -> Result<Action, String> {
    serde_json::from_str::<Action>(value).map_err(|err| err.to_string())
}

/// `expected` is what every form parses to, and it survives its canonical form in JSON and TOML.
fn forms(expected: Action, toml_forms: &[&str], json_forms: &[&str]) -> Action {
    for form in toml_forms {
        assert_eq!(
            from_toml(form).unwrap_or_else(|err| panic!("TOML {form}: {err}")),
            expected,
            "TOML {form}"
        );
    }
    for form in json_forms {
        assert_eq!(
            from_json(form).unwrap_or_else(|err| panic!("JSON {form}: {err}")),
            expected,
            "JSON {form}"
        );
    }
    let canonical = serde_json::to_string(&expected).unwrap();
    assert_eq!(from_json(&canonical).unwrap(), expected, "canonical JSON {canonical}");
    // TOML has no null: an action with a null field has no TOML canonical form.
    if !canonical.contains("null") {
        let text = toml::to_string(&BTreeMap::from([("a", &expected)])).unwrap();
        assert_eq!(
            toml::from_str::<TomlAction>(&text).unwrap().a,
            expected,
            "canonical TOML {text}"
        );
    }
    expected
}

#[test]
fn every_action_parses_in_its_three_forms() {
    let mut seen = BTreeSet::new();
    let mut add = |action: Action| {
        seen.insert(action.name());
    };
    let window = Some(W.to_owned());

    add(forms(
        Action::EXIT,
        &[r#""exit""#, "{ exit = {} }"],
        &[r#""exit""#, r#"{"exit":{}}"#],
    ));
    add(forms(
        Action::vt(3),
        &["{ vt = 3 }", "{ vt = { vt = 3 } }"],
        &[r#"{"vt":3}"#],
    ));
    add(forms(
        Action::ReloadConfig {},
        &[r#""reload-config""#],
        &[r#"{"reload-config":{}}"#],
    ));
    add(forms(
        Action::spawn(Command::Shell("kitty".into())),
        &[r#"{ spawn = "kitty" }"#, r#"{ spawn = { command = "kitty" } }"#],
        &[r#"{"spawn":"kitty"}"#],
    ));
    add(forms(
        Action::Spawn {
            command: Command::Argv(vec!["kitty".into(), "--single-instance".into()]),
            cwd: Some("/tmp".into()),
            env: Some(BTreeMap::from([("A".into(), "1".into())])),
        },
        &[r#"{ spawn = { command = ["kitty", "--single-instance"], cwd = "/tmp", env = { A = "1" } } }"#],
        &[],
    ));
    add(forms(
        Action::EmitEvent {
            name: "bar.reload".into(),
            data: Value::Null,
        },
        &[r#"{ emit-event = "bar.reload" }"#],
        &[r#"{"emit-event":{"name":"bar.reload","data":null}}"#],
    ));
    add(forms(
        Action::FocusWindow {
            id: window.clone(),
            app_id: None,
            title: None,
            raise: true,
            warp_pointer: false,
        },
        &[
            &format!(r#"{{ focus-window = "{W}" }}"#),
            &format!(r#"{{ focus-window = {{ id = "{W}" }} }}"#),
        ],
        &[&format!(r#"{{"focus-window":"{W}"}}"#)],
    ));
    forms(
        Action::FocusWindow {
            id: None,
            app_id: Some("firefox".into()),
            title: None,
            raise: false,
            warp_pointer: true,
        },
        &[r#"{ focus-window = { app_id = "firefox", raise = false, warp_pointer = true } }"#],
        &[],
    );
    add(forms(
        Action::FocusWindowDirection {
            direction: Direction::Left,
        },
        &[r#"{ focus-window-direction = "left" }"#],
        &[],
    ));
    add(forms(
        Action::FocusWindowPrevious {},
        &[r#""focus-window-previous""#],
        &[],
    ));
    add(forms(Action::CycleWindow {}, &[r#""cycle-window""#], &[]));
    add(forms(
        Action::SwitchWindow {
            direction: SwitchDirection::Forward,
        },
        &[
            r#""switch-window""#,
            r#"{ switch-window = "forward" }"#,
            r#"{ switch-window = { direction = "forward" } }"#,
        ],
        &[r#""switch-window""#, r#"{"switch-window":{}}"#],
    ));
    forms(
        Action::SwitchWindow {
            direction: SwitchDirection::Backward,
        },
        &[r#"{ switch-window = "backward" }"#],
        &[r#"{"switch-window":"backward"}"#],
    );
    add(forms(
        Action::CloseWindow { id: None },
        &[r#""close-window""#, "{ close-window = {} }"],
        &[],
    ));
    forms(
        Action::CloseWindow { id: window.clone() },
        &[&format!(r#"{{ close-window = "{W}" }}"#)],
        &[],
    );
    add(forms(
        Action::KillWindow {
            id: None,
            signal: Signal::Kill,
        },
        &[r#""kill-window""#],
        &[],
    ));
    forms(
        Action::KillWindow {
            id: None,
            signal: Signal::Term,
        },
        &[r#"{ kill-window = { signal = "term" } }"#],
        &[],
    );
    add(forms(
        Action::MoveWindow {
            id: None,
            x: 10,
            y: -20,
            relative: true,
        },
        &["{ move-window = { x = 10, y = -20, relative = true } }"],
        &[],
    ));
    add(forms(
        Action::ResizeWindow {
            id: None,
            width: Dimension::Absolute(800),
            height: Dimension::Percent(50.0),
        },
        &[r#"{ resize-window = { width = 800, height = "50%" } }"#],
        &[r#"{"resize-window":{"width":"800","height":"50%"}}"#],
    ));
    add(forms(
        Action::SetWindowGeometry {
            id: None,
            x: 0,
            y: 0,
            width: 640,
            height: 480,
        },
        &["{ set-window-geometry = { x = 0, y = 0, width = 640, height = 480 } }"],
        &[],
    ));
    add(forms(
        Action::CentreWindow { id: None },
        &[r#""centre-window""#, r#""center-window""#, "{ center-window = {} }"],
        &[r#""center-window""#],
    ));
    add(forms(
        Action::MaximizeWindow {
            state: Toggle::Toggle,
            id: None,
        },
        &[r#""maximize-window""#],
        &[],
    ));
    forms(
        Action::MaximizeWindow {
            state: Toggle::On,
            id: None,
        },
        &[r#"{ maximize-window = "on" }"#, "{ maximize-window = true }"],
        &[],
    );
    add(forms(Action::ToggleMaximize {}, &[r#""toggle-maximize""#], &[]));
    add(forms(
        Action::FullscreenWindow {
            state: Toggle::On,
            id: None,
            output: Some(OutputRef::Name("DP-2".into())),
        },
        &[r#"{ fullscreen-window = { state = "on", output = "DP-2" } }"#],
        &[],
    ));
    add(forms(Action::ToggleFullscreen {}, &[r#""toggle-fullscreen""#], &[]));
    add(forms(
        Action::MinimizeWindow {
            state: Toggle::On,
            id: None,
        },
        &[r#""minimize-window""#],
        &[],
    ));
    forms(
        Action::MinimizeWindow {
            state: Toggle::Off,
            id: None,
        },
        &[r#"{ minimize-window = "off" }"#],
        &[],
    );
    add(forms(Action::RestoreWindow { id: None }, &[r#""restore-window""#], &[]));
    add(forms(
        Action::RaiseWindow { id: window.clone() },
        &[&format!(r#"{{ raise-window = "{W}" }}"#)],
        &[],
    ));
    add(forms(Action::LowerWindow { id: None }, &[r#""lower-window""#], &[]));
    add(forms(
        Action::SetWindowUrgent {
            state: Toggle::On,
            id: None,
        },
        &[r#""set-window-urgent""#],
        &[],
    ));
    add(forms(
        Action::TagWindow {
            tag: "term".into(),
            state: Toggle::Toggle,
            id: None,
        },
        &[r#"{ tag-window = "term" }"#],
        &[],
    ));
    add(forms(
        Action::SetWindowOpacity {
            opacity: OpacityArg::Set(0.8),
            id: None,
        },
        &[
            "{ set-window-opacity = 0.8 }",
            "{ set-window-opacity = { opacity = 0.8 } }",
        ],
        &[
            r#"{"set-window-opacity":0.8}"#,
            r#"{"set-window-opacity":{"opacity":0.8}}"#,
        ],
    ));
    forms(
        Action::SetWindowOpacity {
            opacity: OpacityArg::Set(1.0),
            id: window.clone(),
        },
        &[&format!(r#"{{ set-window-opacity = {{ opacity = 1, id = "{W}" }} }}"#)],
        &[],
    );
    forms(
        Action::SetWindowOpacity {
            opacity: OpacityArg::Reset,
            id: None,
        },
        &[r#"{ set-window-opacity = "reset" }"#],
        &[r#"{"set-window-opacity":"reset"}"#],
    );
    add(forms(
        Action::SetWindowBlur {
            state: BlurState::Toggle,
            id: None,
        },
        &[
            r#"{ set-window-blur = "toggle" }"#,
            r#"{ set-window-blur = { state = "toggle" } }"#,
        ],
        &[r#"{"set-window-blur":"toggle"}"#],
    ));
    for (word, state) in [
        ("on", BlurState::On),
        ("off", BlurState::Off),
        ("client", BlurState::Client),
        ("reset", BlurState::Reset),
    ] {
        forms(
            Action::SetWindowBlur {
                state,
                id: window.clone(),
            },
            &[&format!(
                r#"{{ set-window-blur = {{ state = "{word}", id = "{W}" }} }}"#
            )],
            &[],
        );
    }
    add(forms(
        Action::SetWindowNoScreencast {
            state: Toggle::Toggle,
            id: None,
            app: false,
        },
        &[
            r#""set-window-no-screencast""#,
            r#"{ set-window-no-screencast = "toggle" }"#,
            r#"{ set-window-no-screencast = { state = "toggle" } }"#,
        ],
        &[r#"{"set-window-no-screencast":{}}"#],
    ));
    forms(
        Action::SetWindowNoScreencast {
            state: Toggle::On,
            id: window.clone(),
            app: true,
        },
        &[&format!(
            r#"{{ set-window-no-screencast = {{ state = "on", id = "{W}", app = true }} }}"#
        )],
        &[&format!(r#"{{"set-window-no-screencast":{{"state":true,"id":"{W}","app":true}}}}"#)],
    );
    add(forms(
        Action::SetWindowAlwaysOnTop { state: Toggle::Toggle, id: None },
        &[
            r#""set-window-always-on-top""#,
            r#"{ set-window-always-on-top = "toggle" }"#,
            r#"{ set-window-always-on-top = { state = "toggle" } }"#,
        ],
        &[r#"{"set-window-always-on-top":{}}"#],
    ));
    forms(
        Action::SetWindowAlwaysOnTop { state: Toggle::On, id: window.clone() },
        &[&format!(r#"{{ set-window-always-on-top = {{ state = "on", id = "{W}" }} }}"#)],
        &[&format!(r#"{{"set-window-always-on-top":{{"state":true,"id":"{W}"}}}}"#)],
    );
    add(forms(
        Action::SetWindowPinned { state: Toggle::Toggle, id: None },
        &[r#""set-window-pinned""#, r#"{ set-window-pinned = "toggle" }"#],
        &[r#"{"set-window-pinned":{}}"#],
    ));
    forms(
        Action::SetWindowPinned { state: Toggle::Off, id: window.clone() },
        &[&format!(r#"{{ set-window-pinned = {{ state = "off", id = "{W}" }} }}"#)],
        &[&format!(r#"{{"set-window-pinned":{{"state":false,"id":"{W}"}}}}"#)],
    );
    add(forms(
        Action::MoveWindowToWorkspace {
            workspace: WorkspaceRef::Number(4),
            id: None,
            follow: true,
        },
        &[
            "{ move-window-to-workspace = 4 }",
            r#"{ move-window-to-workspace = "4" }"#,
        ],
        &[r#"{"move-window-to-workspace":4}"#],
    ));
    forms(
        Action::MoveWindowToWorkspace {
            workspace: WorkspaceRef::Special("magic".into()),
            id: None,
            follow: true,
        },
        &[r#"{ move-window-to-workspace = "special:magic" }"#],
        &[],
    );
    forms(
        Action::MoveWindowToWorkspace {
            workspace: WorkspaceRef::Number(2),
            id: window.clone(),
            follow: false,
        },
        &[&format!(
            r#"{{ move-window-to-workspace = {{ workspace = 2, id = "{W}", follow = false }} }}"#
        )],
        &[],
    );
    add(forms(
        Action::MoveWindowToOutput {
            output: OutputRef::Direction(Direction::Left),
            id: None,
            follow: true,
        },
        &[r#"{ move-window-to-output = "left" }"#],
        &[],
    ));
    add(forms(
        Action::FocusWorkspace {
            workspace: WorkspaceRef::Number(3),
            output: None,
        },
        &[
            "{ focus-workspace = 3 }",
            r#"{ focus-workspace = "3" }"#,
            "{ focus-workspace = { workspace = 3 } }",
        ],
        &[r#"{"focus-workspace":3}"#, r#"{"focus-workspace":"3"}"#],
    ));
    forms(
        Action::FocusWorkspace {
            workspace: WorkspaceRef::Previous,
            output: None,
        },
        &[r#"{ focus-workspace = "previous" }"#],
        &[],
    );
    forms(
        Action::FocusWorkspace {
            workspace: WorkspaceRef::Relative {
                delta: -1,
                scope: RelScope::Output,
            },
            output: Some(OutputRef::Focused),
        },
        &[r#"{ focus-workspace = { workspace = "-1", output = "focused" } }"#],
        &[],
    );
    add(forms(
        Action::ToggleSpecialWorkspace {
            name: "special".into(),
            output: None,
        },
        &[r#""toggle-special-workspace""#],
        &[],
    ));
    forms(
        Action::ToggleSpecialWorkspace {
            name: "magic".into(),
            output: None,
        },
        &[r#"{ toggle-special-workspace = "magic" }"#],
        &[],
    );
    add(forms(
        Action::RenameWorkspace {
            name: Some("web".into()),
            workspace: None,
        },
        &[r#"{ rename-workspace = "web" }"#],
        &[],
    ));
    forms(
        Action::RenameWorkspace {
            name: None,
            workspace: Some(WorkspaceRef::Name("web".into())),
        },
        &[],
        &[r#"{"rename-workspace":{"name":null,"workspace":"name:web"}}"#],
    );
    forms(
        Action::RenameWorkspace {
            name: None,
            workspace: None,
        },
        &[],
        &[r#"{"rename-workspace":null}"#],
    );
    add(forms(
        Action::MoveWorkspaceToOutput {
            output: OutputRef::Name("DP-2".into()),
            workspace: None,
        },
        &[r#"{ move-workspace-to-output = "DP-2" }"#],
        &[],
    ));
    add(forms(
        Action::FocusOutput {
            output: OutputRef::Name("DP-1".into()),
            warp_pointer: true,
        },
        &[r#"{ focus-output = "DP-1" }"#],
        &[],
    ));
    add(forms(
        Action::SetOutputPower {
            state: Toggle::Off,
            output: OutputRef::All,
        },
        &[r#"{ set-output-power = "off" }"#, "{ set-output-power = false }"],
        &[r#"{"set-output-power":"off"}"#],
    ));
    add(forms(
        Action::ConfigureOutput(Box::new(ConfigureOutput {
            output: "DP-1".into(),
            scale: Some(1.25),
            position: Some([0, 0]),
            ..ConfigureOutput::default()
        })),
        &[r#"{ configure-output = { output = "DP-1", scale = 1.25, position = [0, 0] } }"#],
        &[],
    ));
    add(forms(
        Action::toggle_hdr(OutputRef::All),
        &[r#"{ toggle-hdr = "*" }"#, r#"{ toggle-hdr = { output = "*" } }"#],
        &[r#"{"toggle-hdr":"*"}"#],
    ));
    forms(
        Action::toggle_hdr(OutputRef::Name("DP-1".into())),
        &[r#"{ toggle-hdr = "DP-1" }"#],
        &[],
    );
    add(forms(
        Action::InhibitIdle {
            state: Toggle::Toggle,
            reason: None,
        },
        &[r#""inhibit-idle""#],
        &[],
    ));
    add(forms(
        Action::NightLight { state: Toggle::Toggle },
        &[r#""night-light""#],
        &[],
    ));
    forms(
        Action::NightLight { state: Toggle::On },
        &[r#"{ night-light = "on" }"#, r#"{ night-light = true }"#],
        &[r#"{"night-light":{"state":"on"}}"#],
    );
    add(forms(
        Action::Zoom {
            change: ZoomChange::In(25),
            output: None,
        },
        &[r#"{ zoom = "+25" }"#, r#"{ zoom = { change = "+25" } }"#],
        &[r#"{"zoom":"+25"}"#],
    ));
    forms(
        Action::Zoom {
            change: ZoomChange::Set(200),
            output: Some("DP-1".into()),
        },
        &[r#"{ zoom = { change = "200", output = "DP-1" } }"#],
        &[r#"{"zoom":{"change":"200","output":"DP-1"}}"#],
    );
    add(forms(
        Action::SwitchKeyboardLayout {
            layout: LayoutRef::Next,
        },
        &[r#"{ switch-keyboard-layout = "next" }"#],
        &[],
    ));
    forms(
        Action::SwitchKeyboardLayout {
            layout: LayoutRef::Index(1),
        },
        &["{ switch-keyboard-layout = 1 }"],
        &[],
    );
    add(forms(
        Action::ToggleShortcutsInhibit {},
        &[r#""toggle-shortcuts-inhibit""#],
        &[],
    ));
    add(forms(
        Action::PointerMove { x: 100.5, y: 200.0 },
        &["{ pointer-move = { x = 100.5, y = 200 } }"],
        &[],
    ));
    add(forms(
        Action::PointerMoveRelative { dx: -1.0, dy: 2.0 },
        &[],
        &[r#"{"pointer-move-relative":{"dx":-1,"dy":2}}"#],
    ));
    add(forms(
        Action::PointerButton {
            button: Button::Left,
            state: ButtonState::Click,
        },
        &[r#""pointer-button""#],
        &[],
    ));
    forms(
        Action::PointerButton {
            button: Button::Code(274),
            state: ButtonState::Click,
        },
        &["{ pointer-button = 274 }"],
        &[],
    );
    add(forms(
        Action::PointerScroll {
            dx: 0.0,
            dy: 1.0,
            discrete: true,
            source: ScrollSource::Wheel,
        },
        &["{ pointer-scroll = { dy = 1 } }"],
        &[],
    ));
    add(forms(
        Action::Key {
            key: Some("ctrl+shift+t".into()),
            code: None,
            state: KeyState::Tap,
            binds: false,
        },
        &[],
        &[r#"{"key":"ctrl+shift+t"}"#],
    ));
    forms(
        Action::Key {
            key: None,
            code: Some(30),
            state: KeyState::Press,
            binds: true,
        },
        &[],
        &[r#"{"key":{"code":30,"state":"press","binds":true}}"#],
    );
    add(forms(
        Action::SendKeys {
            keys: KeySeq::One("ctrl+shift+t".into()),
            window: None,
            delay_ms: None,
        },
        &[],
        &[r#"{"send-keys":"ctrl+shift+t"}"#],
    ));
    add(forms(
        Action::Type {
            text: "Hello, wörld € 😀".into(),
            window: None,
            delay_ms: None,
        },
        &[],
        &[r#"{"type":"Hello, wörld € 😀"}"#],
    ));
    add(forms(Action::ReleaseInput {}, &[], &[r#""release-input""#]));
    add(forms(
        Action::Screenshot(ScreenshotAction::default()),
        &[r#""screenshot""#, r#"{ screenshot = "interactive" }"#],
        &[r#""screenshot""#],
    ));
    forms(
        Action::Screenshot(ScreenshotAction {
            target: ShotTarget::FocusedOutput,
            ..ScreenshotAction::default()
        }),
        &[r#"{ screenshot = "focused-output" }"#],
        &[],
    );
    forms(
        Action::Screenshot(ScreenshotAction {
            target: ShotTarget::Output("DP-1".into()),
            clipboard: Some(false),
            notify: Some(false),
            ..ScreenshotAction::default()
        }),
        // Contract A32: the harness's per-output bind.
        &[r#"{ screenshot = { target = { output = "DP-1" }, clipboard = false, notify = false } }"#],
        &[r#"{"screenshot":{"target":{"output":"DP-1"},"clipboard":false,"notify":false}}"#],
    );
    forms(
        Action::Screenshot(ScreenshotAction {
            target: ShotTarget::FocusedOutput,
            edit: true,
            ..ScreenshotAction::default()
        }),
        &[r#"{ screenshot = { target = "focused-output", edit = true } }"#],
        &[],
    );
    forms(
        Action::Screenshot(ScreenshotAction {
            target: ShotTarget::Region(Rect {
                x: 1,
                y: 2,
                width: 3,
                height: 4,
            }),
            ..ScreenshotAction::default()
        }),
        &["{ screenshot = { target = { region = { x = 1, y = 2, width = 3, height = 4 } } } }"],
        &[],
    );
    add(forms(Action::StopSharing {}, &[r#""stop-sharing""#], &[]));
    add(forms(
        Action::StopCapture { session: 7 },
        &["{ stop-capture = 7 }"],
        &[],
    ));
    add(forms(
        Action::MoveWindowInteractive {},
        &[r#""move-window-interactive""#],
        &[],
    ));
    add(forms(
        Action::ResizeWindowInteractive {},
        &[r#""resize-window-interactive""#],
        &[],
    ));

    // The native panel's (S2 contract A5).
    add(forms(
        Action::Lock {},
        &[r#""lock""#, "{ lock = {} }"],
        &[r#""lock""#, r#"{"lock":{}}"#],
    ));
    add(forms(
        Action::PanelToggle {
            popup: PanelPopupName::Launcher,
            output: OutputRef::Focused,
        },
        &[
            r#"{ panel-toggle = "launcher" }"#,
            r#"{ panel-toggle = { popup = "launcher", output = "focused" } }"#,
        ],
        &[
            r#"{"panel-toggle":"launcher"}"#,
            r#"{"panel-toggle":{"popup":"launcher"}}"#,
        ],
    ));
    forms(
        Action::PanelToggle {
            popup: PanelPopupName::ControlCentre,
            output: OutputRef::Name("DP-1".into()),
        },
        &[r#"{ panel-toggle = { popup = "control-centre", output = "DP-1" } }"#],
        &[],
    );
    add(forms(
        Action::Volume {
            change: VolumeChange::Raise(5),
            target: AudioTarget::Output,
        },
        &[
            r#"{ volume = "+5" }"#,
            r#"{ volume = { change = "+5", target = "output" } }"#,
        ],
        &[r#"{"volume":"+5"}"#],
    ));
    forms(
        Action::Volume {
            change: VolumeChange::Set(40),
            target: AudioTarget::Input,
        },
        &[r#"{ volume = { change = "40", target = "input" } }"#],
        &[r#"{"volume":{"change":"40","target":"input"}}"#],
    );
    add(forms(
        Action::ToggleMute {
            target: AudioTarget::Output,
        },
        &[r#""toggle-mute""#, r#"{ toggle-mute = "output" }"#],
        &[r#""toggle-mute""#, r#"{"toggle-mute":{}}"#],
    ));
    forms(
        Action::ToggleMute {
            target: AudioTarget::Input,
        },
        &[r#"{ toggle-mute = "input" }"#],
        &[r#"{"toggle-mute":"input"}"#],
    );
    add(forms(
        Action::Media {
            command: MediaCommand::PlayPause,
        },
        &[
            r#"{ media = "play-pause" }"#,
            r#"{ media = { command = "play-pause" } }"#,
        ],
        &[r#"{"media":"play-pause"}"#],
    ));
    for (word, command) in [
        ("next", MediaCommand::Next),
        ("previous", MediaCommand::Previous),
        ("stop", MediaCommand::Stop),
    ] {
        forms(Action::Media { command }, &[&format!("{{ media = \"{word}\" }}")], &[]);
    }
    add(forms(
        Action::Brightness {
            change: VolumeChange::Lower(5),
        },
        &[r#"{ brightness = "-5" }"#, r#"{ brightness = { change = "-5" } }"#],
        &[r#"{"brightness":"-5"}"#],
    ));
    add(forms(
        Action::SnapWindow {
            target: SnapTarget::Left,
            id: None,
        },
        &[r#"{ snap-window = "left" }"#, r#"{ snap-window = { target = "left" } }"#],
        &[r#"{"snap-window":"left"}"#],
    ));
    for (word, target) in [
        ("right", SnapTarget::Right),
        ("up", SnapTarget::Up),
        ("down", SnapTarget::Down),
        ("maximize", SnapTarget::Maximize),
        ("top-left", SnapTarget::TopLeft),
        ("bottom-right", SnapTarget::BottomRight),
        ("restore", SnapTarget::Restore),
    ] {
        forms(
            Action::SnapWindow { target, id: None },
            &[&format!("{{ snap-window = \"{word}\" }}")],
            &[],
        );
    }

    let all: BTreeSet<&str> = Action::NAMES.iter().copied().collect();
    assert_eq!(seen, all, "every action of 00 §1.4 is exercised");
}

#[test]
fn malformed_actions_are_errors() {
    for bad in [
        // Gone or never canonical (contract A1).
        r#""move-to-workspace""#,
        "{ move-to-workspace = 3 }",
        r#"{ toggle-special = "magic" }"#,
        r#"{ output-power = "off" }"#,
        r#""pin-window""#,
        r#""focus-workspace-previous""#,
        r#""no-such-action""#,
        r#""stop_sharing""#,
        r#""none""#,
        // Shapes.
        r#"{ spawn = "kitty", bogus = 1 }"#,
        r#"{ vt = 2, spawn = "kitty" }"#,
        r#"{ toggle-hdr = "*", vt = 1 }"#,
        "{ nope = 1 }",
        "{}",
        "3",
        "[\"exit\"]",
        "{ exit = 1 }",
        r#"{ cycle-window = "x" }"#,
        "{ vt = {} }",
        r#"{ spawn = { command = "kitty", bogus = 1 } }"#,
        "{ move-window = { x = 1 } }",
        // Values.
        "{ focus-workspace = 0 }",
        "{ focus-workspace = 10000 }",
        r#"{ focus-workspace = "id:3" }"#,
        r#"{ focus-workspace = "+0" }"#,
        r#"{ maximize-window = "sometimes" }"#,
        r#"{ toggle-hdr = "" }"#,
        r#"{ resize-window = { width = "wide", height = 1 } }"#,
        r#"{ kill-window = { signal = "sigkill" } }"#,
        // The opacity is 0.1 to 1.0 or `reset`; the blur one of five words; both are required.
        "{ set-window-opacity = 0 }",
        "{ set-window-opacity = 0.05 }",
        "{ set-window-opacity = 1.5 }",
        "{ set-window-opacity = -1 }",
        r#"{ set-window-opacity = "0.8" }"#,
        r#"{ set-window-opacity = "clear" }"#,
        "{ set-window-opacity = true }",
        r#""set-window-opacity""#,
        r#"{ set-window-blur = "maybe" }"#,
        "{ set-window-blur = true }",
        r#""set-window-blur""#,
        // Rules beyond the types.
        r#""focus-window""#,
        r#"{ emit-event = "Bad Name" }"#,
        r#"{ screenshot = { target = "interactive", edit = true } }"#,
        r#"{ screenshot = { target = { output = "DP-1" }, edit = true } }"#,
        // 03's target spellings are not accepted (A1, A17).
        r#"{ screenshot = "region" }"#,
        r#"{ screenshot = "output" }"#,
        r#"{ screenshot = "window" }"#,
        r#"{ screenshot = "all" }"#,
        // 01's field name for the window is `id`.
        r#"{ close-window = { window = "x" } }"#,
        // The panel's (S2 A5): no `unlock`, closed word sets, the volume always a string.
        r#""unlock""#,
        r#""panel-toggle""#,
        r#"{ panel-toggle = "settings" }"#,
        r#"{ panel-toggle = "control-center" }"#,
        r#"{ panel-toggle = { popup = "launcher", output = "" } }"#,
        "{ lock = 1 }",
        "{ volume = 5 }",
        r#"{ volume = "+0" }"#,
        r#"{ volume = "101" }"#,
        r#"{ volume = "5%" }"#,
        r#"{ volume = { change = "+5", target = "speakers" } }"#,
        r#"{ toggle-mute = "both" }"#,
        r#"{ switch-window = "sideways" }"#,
        r#"{ media = "pause" }"#,
        r#""media""#,
    ] {
        assert!(from_toml(bad).is_err(), "TOML {bad} parsed as {:?}", from_toml(bad));
    }
    for bad in [
        r#"{"key":{}}"#,
        r#"{"key":{"key":"a","code":30}}"#,
        r#"{"rename-workspace":{}}"#,
        r#"{"exit":null}"#,
        r#"{"focus-workspace":-1}"#,
        r#"{"focus-workspace":1.5}"#,
        "null",
    ] {
        assert!(from_json(bad).is_err(), "JSON {bad} parsed");
    }
    let err = from_toml(r#""move-to-workspace""#).unwrap_err();
    assert!(err.contains("unknown action `move-to-workspace`"), "{err}");
}

#[test]
fn bind_values_strip_flags_and_unbind() {
    let parse = |text: &str| {
        toml::from_str::<TomlBinds>(text)
            .map(|binds| binds.binds)
            .map_err(|e| e.to_string())
    };
    let binds = parse(
        r#"[binds]
"XF86AudioRaiseVolume" = { spawn = "wpctl set-volume -l 1 @DEFAULT_AUDIO_SINK@ 5%+", repeat = true, when-locked = true }
"Super+Shift+E" = { exit = {}, when-locked = true }
"Super+Escape" = { toggle-shortcuts-inhibit = {}, when-inhibited = true }
"Super+Q" = "none"
"Print" = "screenshot"
"#,
    )
    .unwrap();
    assert_eq!(
        binds["XF86AudioRaiseVolume"],
        BindValue::Bind {
            action: Action::spawn(Command::Shell("wpctl set-volume -l 1 @DEFAULT_AUDIO_SINK@ 5%+".into())),
            flags: BindFlags {
                repeat: true,
                when_locked: true,
                when_inhibited: false,
                on_release: false
            },
        }
    );
    assert_eq!(
        binds["Super+Shift+E"],
        BindValue::Bind {
            action: Action::EXIT,
            flags: BindFlags {
                when_locked: true,
                ..BindFlags::default()
            }
        }
    );
    assert_eq!(
        binds["Super+Escape"],
        BindValue::Bind {
            action: Action::ToggleShortcutsInhibit {},
            flags: BindFlags {
                when_inhibited: true,
                ..BindFlags::default()
            }
        }
    );
    assert_eq!(binds["Super+Q"], BindValue::Unbind);
    assert_eq!(
        binds["Print"],
        BindValue::action(Action::Screenshot(ScreenshotAction::default()))
    );

    // The IPC never takes the flags: an action is one key.
    assert!(from_json(r#"{"spawn":"kitty","repeat":true}"#).is_err());
    assert!(from_json(r#"{"exit":{},"when-locked":true}"#).is_err());
    assert!(from_json(r#""none""#).is_err());

    // Errors carry the line (and column) of the bad value, as the config's do today.
    for (text, line) in [
        ("[binds]\n\"Super+Return\" = { spawn = \"kitty\", bogus = 1 }\n", 2),
        ("[binds]\n\"A\" = \"exit\"\n\"Super+K\" = { key = \"a\" }\n", 3),
        ("[binds]\n\"Super+K\" = { exit = {}, repeat = 1 }\n", 2),
        ("[binds]\n\"Super+K\" = { action = \"exit\", locked = true }\n", 2),
        ("[binds]\n\n\"Super+X\" = \"stop_sharing\"\n", 3),
    ] {
        let err = parse(text).unwrap_err();
        assert!(err.contains(&format!("line {line}")), "{text}: {err}");
    }
    let err = parse("[binds]\n\"Super+K\" = { key = \"a\" }\n").unwrap_err();
    assert!(err.contains("IPC-only"), "{err}");
}

#[test]
fn skarns_bind_spellings_parse_to_the_expected_actions() {
    // Every bind of config.example.toml.
    let example = toml::from_str::<TomlBinds>(include_str!("../../config.example.toml"))
        .unwrap()
        .binds;
    let focus = |workspace| {
        BindValue::action(Action::FocusWorkspace {
            workspace,
            output: None,
        })
    };
    let mut expected: BTreeMap<String, BindValue> = BTreeMap::from(
        [
            ("Super+Shift+E", BindValue::action(Action::EXIT)),
            ("Alt+F4", BindValue::action(Action::CloseWindow { id: None })),
            ("Super+F11", BindValue::action(Action::ToggleFullscreen {})),
            ("Super+Left", BindValue::action(Action::SnapWindow { target: SnapTarget::Left, id: None })),
            ("Super+Right", BindValue::action(Action::SnapWindow { target: SnapTarget::Right, id: None })),
            ("Super+Up", BindValue::action(Action::SnapWindow { target: SnapTarget::Up, id: None })),
            ("Super+Down", BindValue::action(Action::SnapWindow { target: SnapTarget::Down, id: None })),
            ("Print", BindValue::action(Action::Screenshot(ScreenshotAction::default()))),
            ("Super+Escape", BindValue::action(Action::ToggleShortcutsInhibit {})),
            ("Super+MouseLeft", BindValue::action(Action::MoveWindowInteractive {})),
            ("Super+MouseRight", BindValue::action(Action::ResizeWindowInteractive {})),
        ]
        .map(|(chord, value)| (chord.to_owned(), value)),
    );
    for n in 1..=9 {
        expected.insert(format!("Super+{n}"), focus(WorkspaceRef::Number(n)));
        let moved = Action::MoveWindowToWorkspace {
            workspace: WorkspaceRef::Number(n),
            id: None,
            follow: true,
        };
        expected.insert(format!("Super+Shift+{n}"), BindValue::action(moved));
    }
    // Three fingers push the workspaces along: to the left brings the one to the right.
    for (chord, delta) in [("Swipe3Left", 1), ("Swipe3Right", -1)] {
        let workspace = WorkspaceRef::Relative { delta, scope: RelScope::Numbers };
        expected.insert(chord.to_owned(), focus(workspace));
    }
    for (chord, value) in &example {
        assert_eq!(expected.get(chord.as_str()), Some(value), "{chord}");
    }
    assert_eq!(example.len(), expected.len());

    // The spellings of src/config/mod.rs's tests.
    let binds = toml::from_str::<TomlBinds>(
        r#"[binds]
"Super+T" = { spawn = ["kitty", "--single-instance"] }
"Super+F3" = { vt = 3 }
"Super+F2" = { vt = 2 }
"#,
    )
    .unwrap()
    .binds;
    assert_eq!(
        binds["Super+T"],
        BindValue::action(Action::spawn(Command::Argv(vec![
            "kitty".into(),
            "--single-instance".into()
        ])))
    );
    assert_eq!(binds["Super+F3"], BindValue::action(Action::vt(3)));
    assert_eq!(binds["Super+F2"], BindValue::action(Action::vt(2)));

    // Contract A33's defaults, WM.18's `[binds]` section.
    let defaults = toml::from_str::<TomlBinds>(
        r#"[binds]
"Super+Shift+E" = "exit"
"Super+Shift+R" = "reload-config"
"Super+Return" = { spawn = "${TERMINAL:-kitty}" }
"Super+Q" = "close-window"
"Alt+F4" = "close-window"
"Super+M" = "toggle-maximize"
"Super+Up" = { maximize-window = "on" }
"Super+Down" = { maximize-window = "off" }
"Super+F" = "toggle-fullscreen"
"Super+N" = "minimize-window"
"Super+Shift+N" = "restore-window"
"Super+Tab" = "cycle-window"
"Super+1" = { focus-workspace = 1 }
"Super+Shift+1" = { move-window-to-workspace = 1 }
"Super+Page_Up" = { focus-workspace = "-1" }
"Super+Page_Down" = { focus-workspace = "+1" }
"Super+Shift+Left" = { move-window-to-output = "left" }
"Super+Shift+Right" = { move-window-to-output = "right" }
"Print" = "screenshot"
"Shift+Print" = { screenshot = "focused-output" }
"Alt+Print" = { screenshot = "focused-window" }
"Super+H" = { toggle-hdr = "*" }
"Super+Escape" = "toggle-shortcuts-inhibit"
"Super+Shift+Escape" = "stop-sharing"
"Super+MouseLeft" = "move-window-interactive"
"Super+MouseRight" = "resize-window-interactive"
"#,
    )
    .unwrap()
    .binds;
    assert_eq!(defaults.len(), 26);
    assert_eq!(
        defaults["Super+Shift+1"],
        BindValue::action(Action::MoveWindowToWorkspace {
            workspace: WorkspaceRef::Number(1),
            id: None,
            follow: true
        })
    );
    assert_eq!(
        defaults["Super+Page_Up"],
        BindValue::action(Action::FocusWorkspace {
            workspace: WorkspaceRef::Relative {
                delta: -1,
                scope: RelScope::Output
            },
            output: None
        })
    );
    assert_eq!(
        defaults["Super+Up"],
        BindValue::action(Action::MaximizeWindow {
            state: Toggle::On,
            id: None
        })
    );

    // 03 §14.2's commented examples.
    let shots = toml::from_str::<TomlBinds>(
        r#"[binds]
"Print" = "screenshot"
"Shift+Print" = { screenshot = "focused-output" }
"Alt+Print" = { screenshot = "focused-window" }
"Ctrl+Print" = { screenshot = "all-outputs" }
"Super+Print" = { screenshot = { target = "focused-output", edit = true } }
"#,
    )
    .unwrap()
    .binds;
    assert_eq!(shots.len(), 5);
}

/// One action per name, from the golden file.
fn one_of_each() -> Vec<Action> {
    let mut seen = BTreeSet::new();
    include_str!("golden/actions.jsonl")
        .lines()
        .map(|line| serde_json::from_str::<Action>(line).unwrap())
        .filter(|action| seen.insert(action.name()))
        .collect()
}

#[test]
fn bindable_pointer_only_and_classes_are_exact() {
    let ipc_only = [
        "pointer-move",
        "pointer-move-relative",
        "pointer-button",
        "pointer-scroll",
        "key",
        "send-keys",
        "type",
        "release-input",
    ];
    let pointer_only = ["move-window-interactive", "resize-window-interactive"];
    // 00 §1.4's class column.
    let class_of = |name: &str| match name {
        "exit" | "vt" | "lock" => Class::Session,
        "reload-config" | "spawn" => Class::Exec,
        "focus-output" | "set-output-power" | "configure-output" | "toggle-hdr" | "inhibit-idle" | "brightness" | "night-light"
        | "zoom" => Class::Output,
        "screenshot" | "stop-sharing" | "stop-capture" | "set-window-no-screencast" => Class::Capture,
        name if ipc_only.contains(&name) => Class::Input,
        _ => Class::Window,
    };
    let actions = one_of_each();
    assert_eq!(actions.len(), Action::NAMES.len());
    for action in &actions {
        let name = action.name();
        assert_eq!(action.bindable(), !ipc_only.contains(&name), "{name}");
        assert_eq!(action.pointer_only(), pointer_only.contains(&name), "{name}");
        assert_eq!(action.class(), class_of(name), "{name}");
        assert_eq!(
            Action::primary_field(name).is_some(),
            primary_expected(name),
            "{name}'s primary field"
        );
    }
}

/// The actions 00 §1.4 gives a bold (primary) field.
fn primary_expected(name: &str) -> bool {
    !matches!(
        name,
        "exit"
            | "reload-config"
            | "focus-window-previous"
            | "cycle-window"
            | "toggle-maximize"
            | "toggle-fullscreen"
            | "configure-output"
            | "toggle-shortcuts-inhibit"
            | "pointer-move"
            | "pointer-move-relative"
            | "pointer-scroll"
            | "release-input"
            | "stop-sharing"
            | "move-window-interactive"
            | "resize-window-interactive"
            | "lock"
    )
}

#[test]
fn the_primary_field_is_what_a_scalar_fills() {
    for action in one_of_each() {
        let name = action.name();
        let Some(field) = Action::primary_field(name) else {
            continue;
        };
        let canonical = serde_json::to_value(&action).unwrap();
        let Some(value) = canonical[name].get(field).cloned() else {
            continue;
        };
        if value.is_object() {
            continue; // a table value is the fields, never the primary field
        }
        let short = json!({ name: value });
        let parsed = match Action::from_value(short.clone()) {
            Ok(parsed) => parsed,
            // `move-window`, `resize-window`, …: the id alone leaves required fields out.
            Err(err) if err.contains("missing field") => continue,
            Err(err) => panic!("{short}: {err}"),
        };
        assert_eq!(
            serde_json::to_value(&parsed).unwrap()[name][field],
            canonical[name][field],
            "{name}"
        );
    }
}
