//! The wire contract: every method, reply, event, action and object in `tests/golden/*.jsonl`
//! parses into the crate's types and serialises back to exactly the same JSON. A change to a
//! golden line is a change to the wire and must follow 02 §5 (additive within major 1).

use std::collections::{BTreeSet, HashMap};

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use skarn_ipc::request::*;
use skarn_ipc::wire::{ClientMessage, Reply, ReplyResult, RequestId, ServerMessage};
use skarn_ipc::{Action, ErrorBody, Event};

fn lines(name: &str) -> Vec<Value> {
    let path = format!("{}/tests/golden/{name}", env!("CARGO_MANIFEST_DIR"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|err| panic!("{path}: {err}"));
    text.lines()
        .enumerate()
        .map(|(n, line)| serde_json::from_str(line).unwrap_or_else(|err| panic!("{name}:{}: {err}", n + 1)))
        .collect()
}

/// Parses `value` as `T` and serialises it again: the result must be the same JSON.
fn round_trip<T: Serialize + DeserializeOwned>(what: &str, value: &Value) {
    let parsed: T = serde_json::from_value(value.clone()).unwrap_or_else(|err| panic!("{what}: {err}\n{value}"));
    let back = serde_json::to_value(&parsed).unwrap();
    assert_eq!(&back, value, "{what} does not round-trip");
}

/// Round-trips an `ok` object through the reply type of `method`, checking the `Method` impls.
fn reply_round_trip(method: &str, ok: &Value) {
    fn check<P: Method>(method: &str, ok: &Value) {
        assert_eq!(P::NAME, method);
        round_trip::<P::Reply>(method, ok);
    }
    macro_rules! dispatch {
        ($($name:literal => $params:ty),+ $(,)?) => {
            match method {
                $($name => check::<$params>(method, ok),)+
                other => panic!("no reply type for `{other}`"),
            }
        };
    }
    dispatch! {
        "hello" => HelloParams,
        "version" => VersionParams,
        "permissions" => PermissionsParams,
        "sync" => SyncParams,
        "subscribe" => SubscribeParams,
        "unsubscribe" => UnsubscribeParams,
        "action" => Action,
        "batch" => BatchParams,
        "windows" => WindowsParams,
        "window" => WindowParams,
        "focused-window" => FocusedWindowParams,
        "window-at" => WindowAtParams,
        "window-icon" => WindowIconParams,
        "workspaces" => WorkspacesParams,
        "workspace" => WorkspaceParams,
        "focused-workspace" => FocusedWorkspaceParams,
        "outputs" => OutputsParams,
        "identify-outputs" => IdentifyOutputsParams,
        "output-settings" => OutputSettingsParams,
        "preview-outputs" => PreviewOutputsParams,
        "keep-output-preview" => KeepOutputPreviewParams,
        "revert-output-preview" => RevertOutputPreviewParams,
        "output-preview-status" => OutputPreviewStatusParams,
        "output" => OutputParams,
        "focused-output" => FocusedOutputParams,
        "focus" => FocusParams,
        "layers" => LayersParams,
        "keyboard" => KeyboardParams,
        "input-devices" => InputDevicesParams,
        "cursor" => CursorParams,
        "binds" => BindsParams,
        "capture-chord" => CaptureChordParams,
        "config" => ConfigParams,
        "config-get" => ConfigGetParams,
        "capture-sessions" => CaptureSessionsParams,
        "session" => SessionParams,
        "screenshot" => ScreenshotParams,
        "pick-color" => PickColorParams,
        "pick-window" => PickWindowParams,
        "register-bind" => RegisterBindParams,
        "unregister-bind" => UnregisterBindParams,
        "clipboard-history" => ClipboardHistoryParams,
        "clipboard-entry" => ClipboardEntryParams,
        "clipboard-copy" => ClipboardCopyParams,
        "clipboard-delete" => ClipboardDeleteParams,
        "clipboard-clear" => ClipboardClearParams,
        "clipboard-set" => ClipboardSetParams,
    }
}

#[test]
fn every_method_and_its_reply_round_trip() {
    let mut methods = HashMap::new();
    for line in lines("requests.jsonl") {
        round_trip::<ClientMessage>("request", &line);
        let message: ClientMessage = serde_json::from_value(line).unwrap();
        if let Some(id) = message.id {
            assert!(methods.insert(id, message.request.method()).is_none(), "duplicate id");
        }
    }
    let covered: BTreeSet<&str> = methods.values().copied().collect();
    let all: BTreeSet<&str> = Request::METHODS.iter().copied().collect();
    assert_eq!(covered, all, "every method has a golden request");

    let mut replied = BTreeSet::new();
    let mut errors = 0;
    for line in lines("replies.jsonl") {
        round_trip::<Reply>("reply", &line);
        round_trip::<ServerMessage>("reply as a server message", &line);
        let reply: Reply = serde_json::from_value(line).unwrap();
        match &reply.result {
            ReplyResult::Ok(ok) => {
                let id = reply.id.clone().expect("golden replies have ids");
                let method = methods
                    .get(&id)
                    .unwrap_or_else(|| panic!("reply {id} answers no request"));
                reply_round_trip(method, ok);
                replied.insert(*method);
            }
            ReplyResult::Error(error) => {
                round_trip::<ErrorBody>("error", &serde_json::to_value(error).unwrap());
                errors += 1;
            }
        }
    }
    assert_eq!(replied, all, "every method has a golden reply");
    assert!(errors > 0);
}

#[test]
fn every_event_round_trips() {
    let mut names = BTreeSet::new();
    for line in lines("events.jsonl") {
        round_trip::<Event>("event", &line);
        round_trip::<ServerMessage>("event as a server message", &line);
        let event: Event = serde_json::from_value(line.clone()).unwrap();
        assert_eq!(event.name(), line["event"]);
        names.insert(event.name());
    }
    let all: BTreeSet<&str> = Event::NAMES.iter().copied().collect();
    assert_eq!(names, all, "every event has a golden line");
}

#[test]
fn every_action_round_trips_in_its_canonical_form() {
    let mut names = BTreeSet::new();
    for line in lines("actions.jsonl") {
        round_trip::<Action>("action", &line);
        let action: Action = serde_json::from_value(line.clone()).unwrap();
        assert_eq!(line.as_object().unwrap().keys().next().unwrap(), action.name());
        names.insert(action.name());
    }
    let all: BTreeSet<&str> = Action::NAMES.iter().copied().collect();
    assert_eq!(names, all, "every action has a golden line");
}

#[test]
fn clients_ignore_what_they_do_not_know() {
    // Unknown fields in objects, unknown enum values and unknown events are accepted.
    let line = lines("replies.jsonl")
        .into_iter()
        .find(|line| line["id"] == 10)
        .unwrap();
    let mut window = line["ok"]["window"].clone();
    window["future_field"] = Value::from(1);
    window["pid_source"] = Value::from("x11-telepathy");
    window["decorations"] = Value::from("hybrid");
    window["icon"]["source"] = Value::from("hologram");
    let window: skarn_ipc::model::Window = serde_json::from_value(window).unwrap();
    assert_eq!(window.pid_source, Some(skarn_ipc::model::PidSource::Unknown));
    assert_eq!(window.decorations, skarn_ipc::model::DecorationMode::Unknown);
    assert_eq!(window.icon.source, skarn_ipc::model::IconSourceKind::Unknown);

    let output: skarn_ipc::model::Output = serde_json::from_str(r#"{"name":"DP-9","power":"standby"}"#).unwrap();
    assert_eq!(output.brightness, 1.0, "older peers default to undimmed presentation");
    assert_eq!(output.power, skarn_ipc::model::Power::Unknown);
    assert_eq!(output.name, "DP-9", "missing fields take their defaults");
    let focus: skarn_ipc::model::Focus = serde_json::from_str(r#"{"keyboard":"eyes"}"#).unwrap();
    assert_eq!(focus.keyboard, skarn_ipc::model::KeyboardHolder::Unknown);

    let event: Event = serde_json::from_str(r#"{"event":"window-teleported","id":"x"}"#).unwrap();
    assert_eq!(event, Event::Unknown);
    let message: ServerMessage = serde_json::from_str(r#"{"id":"z","error":{"code":"quota","message":"m"}}"#).unwrap();
    let ServerMessage::Reply(Reply {
        id: Some(RequestId::String(id)),
        result: ReplyResult::Error(error),
    }) = message
    else {
        panic!()
    };
    assert_eq!((id.as_str(), error.code), ("z", skarn_ipc::ErrorCode::Unknown));
    let info: skarn_ipc::model::ScreenshotInfo =
        serde_json::from_str(r#"{"action":"blur","clipboard":"video","extra":[]}"#).unwrap();
    assert_eq!(info.action, skarn_ipc::model::FinishAction::Unknown);
    assert_eq!(info.clipboard, Some(skarn_ipc::model::ClipboardContent::Unknown));
}

#[test]
fn every_method_has_its_class() {
    use skarn_ipc::class::{Class, ClassSet};
    // 02 §8 and §12.3.
    let expected = |method: &str| -> Option<Class> {
        match method {
            "hello" | "permissions" | "unsubscribe" | "sync" | "batch" => None,
            "cursor" => Some(Class::Cursor),
            "identify-outputs" | "preview-outputs" | "keep-output-preview" | "revert-output-preview" | "output-preview-status" => Some(Class::Output),
            "screenshot" | "pick-color" => Some(Class::Capture),
            "capture-chord" | "register-bind" | "unregister-bind" => Some(Class::Binds),
            m if m.starts_with("clipboard-") => Some(Class::Clipboard),
            _ => Some(Class::Read),
        }
    };
    let mut checked = BTreeSet::new();
    for line in lines("requests.jsonl") {
        let message: ClientMessage = serde_json::from_value(line).unwrap();
        let method = message.request.method();
        if method == "action" {
            let Request::Action(action) = &message.request else {
                unreachable!()
            };
            assert_eq!(message.request.class(), Some(action.class()));
            assert_eq!(message.request.classes(), ClassSet::from(action.class()));
        } else if checked.insert(method) {
            assert_eq!(message.request.class(), expected(method), "{method}");
        }
    }
    assert_eq!(checked.len(), Request::METHODS.len() - 1);
}

#[test]
fn skarn_rejects_unknown_request_fields() {
    for line in lines("requests.jsonl") {
        let method = line["method"].as_str().unwrap();
        // For `action` this is a second key beside the action's name, an error as well.
        let mut params = line["params"].clone();
        params["bogus"] = Value::from(1);
        let err = Request::from_parts(method, Some(params)).unwrap_err();
        assert_eq!(err.code, skarn_ipc::ErrorCode::InvalidParams, "{method}");
    }
    // Nested objects are strict too.
    let err = Request::from_parts(
        "screenshot",
        Some(serde_json::json!({"save": {"file": "/a", "mode": 1}})),
    );
    assert!(err.is_err());
    let err = Request::from_parts(
        "action",
        Some(serde_json::json!({"spawn": {"command": "a", "shell": true}})),
    );
    assert!(err.is_err());
    // A contract A36 field.
    let params: ScreenshotParams = serde_json::from_str(r#"{"decorations":true,"hide_caller":true}"#).unwrap();
    assert!(params.decorations && params.hide_caller);
}
