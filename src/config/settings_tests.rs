//! The settings field inventory is checked against the real serde visitors, including
//! optional fields and rules whose default serialisation is empty. This test lives in
//! Skarn so the small settings library need not link the compositor or Smithay.

use super::*;
use crate::effects::config::*;
use crate::panel::config::*;
use serde::{
    de::{self, DeserializeOwned, Visitor},
    Serialize,
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

struct Fields;
impl<'de> de::Deserializer<'de> for Fields {
    type Error = de::value::Error;
    fn deserialize_any<V: Visitor<'de>>(self, _: V) -> Result<V::Value, Self::Error> {
        Err(de::Error::custom("expected a config struct"))
    }
    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _: &'static str,
        fields: &'static [&'static str],
        _: V,
    ) -> Result<V::Value, Self::Error> {
        Err(de::Error::custom(fields.join("\n")))
    }
    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 u8 u16 u32 u64 f32 f64 char str string bytes byte_buf
        option unit unit_struct newtype_struct seq tuple tuple_struct map enum identifier ignored_any
    }
}

fn keys<T: DeserializeOwned>() -> BTreeSet<String> {
    match T::deserialize(Fields) {
        Err(error) => error.to_string().lines().map(str::to_owned).collect(),
        Ok(_) => panic!("field probe unexpectedly succeeded"),
    }
}

fn add<T: Default + DeserializeOwned + Serialize>(out: &mut BTreeMap<String, Value>, table: &str) {
    let value = serde_json::to_value(T::default()).unwrap();
    for key in keys::<T>() {
        out.insert(
            format!("{table}.{key}"),
            value.get(&key).cloned().unwrap_or(Value::Null),
        );
    }
}

fn reference() -> BTreeMap<String, Value> {
    let mut out = BTreeMap::new();
    add::<GeneralConfig>(&mut out, "general");
    add::<InputConfig>(&mut out, "input");
    out.remove("input.touchpad");
    add::<devices::TouchpadConfig>(&mut out, "input.touchpad");
    out.remove("input.touchscreen");
    add::<devices::TouchscreenConfig>(&mut out, "input.touchscreen");
    out.remove("input.tablet");
    add::<devices::TabletConfig>(&mut out, "input.tablet");
    out.remove("input.devices");
    add::<devices::DeviceConfig>(&mut out, "input.devices.{device}");
    add::<OutputConfig>(&mut out, "outputs.{output}");
    add::<CaptureConfig>(&mut out, "capture");
    add::<crate::decor::DecorationsConfig>(&mut out, "decorations");
    add::<crate::workspace::WorkspacesConfig>(&mut out, "workspaces");
    out.remove("workspaces.rules");
    add::<crate::workspace::config::WorkspaceRule>(&mut out, "workspaces.rules.{workspace}");
    add::<crate::ipc::IpcConfig>(&mut out, "ipc");
    add::<crate::switcher::SwitcherConfig>(&mut out, "switcher");
    add::<crate::snap::SnapConfig>(&mut out, "snap");
    add::<crate::night_light::NightLightConfig>(&mut out, "night_light");
    add::<crate::lid::LidConfig>(&mut out, "lid");
    add::<crate::screenshot::ScreenshotConfig>(&mut out, "screenshot");
    add::<crate::power::IdleConfig>(&mut out, "idle");
    add::<crate::lock::LockConfig>(&mut out, "lock");
    add::<PanelConfig>(&mut out, "panel");
    macro_rules! panel {
        ($($name:literal => $ty:ty),* $(,)?) => { $(
            out.remove(concat!("panel.", $name));
            add::<$ty>(&mut out, concat!("panel.", $name));
        )* };
    }
    panel! {
        "launcher" => LauncherConfig, "weather" => WeatherConfig,
        "notifications" => NotificationsConfig, "clipboard" => ClipboardConfig,
        "wallpaper" => WallpaperConfig, "mixer" => MixerConfig,
        "tray" => TrayConfig, "network" => NetworkConfig, "bluetooth" => BluetoothConfig,
        "system_monitor" => SystemMonitorConfig,
    }
    out.remove("panel.effects");
    add::<PanelEffectFields>(&mut out, "panel.effects.{kind}");
    add::<BlurConfig>(&mut out, "blur");
    add::<crate::anim::AnimConfig>(&mut out, "animations");
    add::<crate::shadows::ShadowsConfig>(&mut out, "shadows");
    add::<WindowRule>(&mut out, "window_rule.{rule}");
    add::<LayerRule>(&mut out, "layer_rule.{rule}");
    add::<PanelRule>(&mut out, "panel_rule.{rule}");
    for table in ["window_rule", "layer_rule", "panel_rule"] {
        out.remove(&format!("{table}.{{rule}}.exclude"));
    }
    add::<WindowMatch>(&mut out, "window_rule.{rule}.exclude");
    add::<LayerMatch>(&mut out, "layer_rule.{rule}.exclude");
    add::<PanelMatch>(&mut out, "panel_rule.{rule}.exclude");
    out.insert("binds.{chord}".into(), Value::Null);
    out
}

#[test]
fn settings_covers_every_config_field_and_default() {
    assert_eq!(
        skarn_settings::schema::ACTIONS,
        skarn_ipc::action::Action::NAMES
    );
    assert_eq!(
        keys::<PanelEffects>(),
        skarn_settings::schema::PANEL_KINDS
            .iter()
            .map(|k| (*k).to_owned())
            .collect()
    );
    let reference = reference();
    let roots: BTreeSet<_> = reference
        .keys()
        .map(|key| key.split('.').next().unwrap().to_owned())
        .collect();
    assert_eq!(
        roots,
        keys::<Config>(),
        "a new config table needs settings coverage"
    );
    let described: BTreeSet<_> = skarn_settings::schema::fields()
        .iter()
        .map(|field| field.id())
        .collect();
    assert_eq!(
        described,
        reference.keys().cloned().collect(),
        "settings fields differ from the actual serde schema"
    );
    for field in skarn_settings::schema::fields() {
        let expected = &reference[&field.id()];
        let actual = field
            .default
            .as_deref()
            .map(|text| {
                let table: Value = toml::from_str(&format!("value = {text}")).unwrap();
                table["value"].clone()
            })
            .unwrap_or(Value::Null);
        if let (Some(actual), Some(expected)) = (actual.as_f64(), expected.as_f64()) {
            assert!(
                (actual - expected).abs() < 1e-7,
                "default of {}",
                field.id()
            );
        } else {
            assert_eq!(&actual, expected, "default of {}", field.id());
        }
    }
}

fn field_config(field: &skarn_settings::schema::Field, value: &str) -> String {
    let mut parts = field.path.clone();
    let key = parts.pop().unwrap();
    if parts[0] == "binds" {
        return format!("[binds]\n\"Super+F12\" = {value}\n");
    }
    for part in &mut parts {
        *part = match part.as_str() {
            "{output}" => "DP-TEST".into(),
            "{workspace}" => "1".into(),
            "{kind}" => "bar".into(),
            other => other.to_owned(),
        };
    }
    let mut prefix = String::new();
    if parts.get(1).is_some_and(|p| p == "{rule}") {
        parts.remove(1);
        prefix = format!("[[{}]]\n", parts[0]);
        if parts.len() == 1 {
            parts.clear();
        }
    }
    if !parts.is_empty() {
        let header = parts
            .iter()
            .map(|p| serde_json::to_string(p).unwrap())
            .collect::<Vec<_>>()
            .join(".");
        prefix.push_str(&format!("[{header}]\n"));
    }
    prefix.push_str(&format!("{key} = {value}\n"));
    if field.id() == "panel.weather.latitude" {
        prefix.push_str("longitude = 0.0\n");
    }
    if field.id() == "panel.weather.longitude" {
        prefix.push_str("latitude = 0.0\n");
    }
    if field.id() == "night_light.latitude" {
        prefix.push_str("longitude = 0.0\n");
    }
    if field.id() == "night_light.longitude" {
        prefix.push_str("latitude = 0.0\n");
    }
    // The maximum toast time is constrained by the minimum in the same table.
    if field.id() == "panel.notifications.toast_max_seconds" {
        prefix.push_str("toast_min_seconds = 1.0\n");
    }
    if field.id() == "panel.notifications.toast_min_seconds" {
        prefix.push_str("toast_max_seconds = 300.0\n");
    }
    prefix
}

#[test]
fn settings_samples_choices_and_numeric_boundaries_parse() {
    for field in skarn_settings::schema::fields() {
        let mut values = vec![field.sample.clone()];
        values.extend(field.default.iter().cloned());
        values.extend(
            field
                .choices
                .iter()
                .map(|v| serde_json::to_string(v).unwrap()),
        );
        for boundary in [field.min, field.max].into_iter().flatten() {
            values.push(if field.kind == skarn_settings::schema::Kind::Integer {
                (boundary as i64).to_string()
            } else {
                format!("{boundary:?}")
            });
        }
        for value in values {
            let config = field_config(field, &value);
            if let Err(error) = parse(&config) {
                panic!("{} = {value}: {error}\n{config}", field.id());
            }
        }
        if field.id() != "input.accel_speed" && field.id() != "outputs.{output}.scale" {
            for outside in [field.min.map(|n| n - 1.0), field.max.map(|n| n + 1.0)]
                .into_iter()
                .flatten()
            {
                let value = if field.kind == skarn_settings::schema::Kind::Integer {
                    (outside as i64).to_string()
                } else {
                    format!("{outside:?}")
                };
                assert!(
                    parse(&field_config(field, &value)).is_err(),
                    "{} accepts {value} beyond its declared bounds",
                    field.id()
                );
            }
        }
    }
}

/// A maintainer can inspect this one-line reference when updating field metadata.
/// It is never run by the GUI and performs no filesystem or session operations.
#[test]
#[ignore = "prints the compositor schema for updating the settings inventory"]
fn print_settings_reference() {
    println!(
        "SETTINGS_REFERENCE={}",
        serde_json::to_string(&reference()).unwrap()
    );
}

#[test]
fn software_brightness_rejects_nonfinite_and_out_of_range_files() {
    for value in ["nan", "inf", "-inf", "0.0", "0.049", "1.001"] {
        assert!(
            parse(&format!("[outputs.TEST]\nbrightness = {value}\n")).is_err(),
            "{value}"
        );
    }
}

#[test]
fn sdr_saturation_is_a_number_from_zero_to_two() {
    let of = |config: &Config, name: &str| {
        crate::backend::apply::OutputOverrides::default().effective(config, name).sdr_saturation
    };
    assert_eq!(of(&parse("").unwrap(), "TEST"), 1.0);
    for value in ["nan", "inf", "-inf", "-0.01", "2.001"] {
        assert!(
            parse(&format!("[outputs.TEST]\nsdr_saturation = {value}\n")).is_err(),
            "{value}"
        );
    }
    for (value, expected) in [("0", 0.0), ("0.0", 0.0), ("1.25", 1.25), ("2", 2.0)] {
        let config = parse(&format!("[outputs.TEST]\nsdr_saturation = {value}\n")).unwrap();
        assert_eq!(of(&config, "TEST"), expected, "{value}");
    }
    // Inherited from the defaults for all outputs, one key at a time.
    let config = parse("[outputs.\"*\"]\nsdr_saturation = 1.5\n[outputs.TEST]\nsdr_white = 250\n").unwrap();
    assert_eq!(of(&config, "TEST"), 1.5);
    assert_eq!(of(&config, "OTHER"), 1.5);
}

#[test]
fn connector_fields_inherit_individually_and_explicit_defaults_override_wildcards() {
    let config = parse(r#"
[outputs."*"]
enabled = false
hdr = "auto"
scale = 1.5
brightness = 0.6
[outputs.DP-1]
enabled = true
hdr = "off"
position = [-1920, 0]
"#).unwrap();
    let resolved = crate::backend::apply::OutputOverrides::default().effective(&config, "DP-1");
    assert!(resolved.enabled);
    assert_eq!(resolved.hdr, ColorMode::Sdr);
    assert_eq!(resolved.scale, Some(1.5));
    assert_eq!(resolved.brightness, 0.6);
    assert_eq!(resolved.position, Some([-1920, 0]));
}


#[test]
fn settings_action_form_seeds_are_valid_config_bindings() {
    fn literal(value: &Value) -> String {
        match value {
            Value::Null => "\"\"".into(),
            Value::String(s) => serde_json::to_string(s).unwrap(),
            Value::Array(values) => format!("[{}]", values.iter().map(literal).collect::<Vec<_>>().join(", ")),
            Value::Object(values) => format!("{{ {} }}", values.iter().map(|(key, v)| format!("{} = {}", serde_json::to_string(key).unwrap(), literal(v))).collect::<Vec<_>>().join(", ")),
            _ => value.to_string(),
        }
    }
    let metadata: Value = serde_json::from_str(include_str!("../../settings/data/actions.json")).unwrap();
    for spec in metadata.as_array().unwrap() {
        let name = spec["name"].as_str().unwrap();
        let action = skarn_ipc::Action::from_value(serde_json::json!({ name: spec["seed"] })).unwrap();
        if !action.bindable() { continue; }
        let chord = if action.pointer_only() { "Super+MouseLeft" } else { "Super+Ctrl+Alt+Shift+F10" };
        let value = skarn_ipc::bind::BindValue::Bind { action, flags: Default::default() }.to_value();
        let file = format!("[binds]\n\"{chord}\" = {}\n", literal(&value));
        parse(&file).unwrap_or_else(|error| panic!("{name}: {error}\n{file}"));
    }
}
