//! Connector fields share the inventory and file engine with every other settings page.
//! Only the default changes: Reset on a connector means inherit that individual wildcard key.
use skarn_ipc::{action::ConfigureOutput, request::OutputSettingsReply};
use skarn_settings::{
    document::{key_path, value_text, Document},
    schema::{self, Field},
};

pub fn field(doc: &Document, index: usize, name: &str) -> Field {
    let mut field = schema::fields()[index].clone();
    field.path[1] = name.into();
    if name != "*" {
        if let Some(value) = doc
            .value(&key_path(&["outputs", "*", &field.path[2]]))
            .and_then(|i| i.as_value())
        {
            field.default = Some(value_text(value));
        }
    }
    field
}

pub fn fields() -> impl Iterator<Item = (usize, &'static Field)> {
    schema::fields()
        .iter()
        .enumerate()
        .filter(|(_, f)| f.path.first().is_some_and(|k| k == "outputs"))
}

fn resolved(doc: &Document, name: &str, template: &Field) -> Option<toml_edit::Value> {
    doc.value(&key_path(&["outputs", name, &template.path[2]]))
        .or_else(|| doc.value(&key_path(&["outputs", "*", &template.path[2]])))
        .and_then(|i| i.as_value())
        .cloned()
        .or_else(|| template.default.as_ref().and_then(|v| v.parse().ok()))
}

/// Complete replacement patches prevent a previous runtime nullable value surviving Reset.
/// The schema drift check ensures newly added output keys also reach this conversion.
pub fn patches(doc: &Document, live: &OutputSettingsReply) -> Result<Vec<ConfigureOutput>, String> {
    live.outputs
        .iter()
        .map(|output| {
            let mut map = serde_json::Map::new();
            let mut clear = Vec::new();
            map.insert("output".into(), output.name.clone().into());
            map.insert("reset".into(), true.into());
            for (_, field) in fields() {
                let key = field.path[2].clone();
                match resolved(doc, &output.name, field) {
                    Some(value) => {
                        let wrapped = format!("value = {value}");
                        let parsed: std::collections::BTreeMap<String, serde_json::Value> =
                            toml_edit::de::from_str(&wrapped).map_err(|e| e.to_string())?;
                        map.insert(key, parsed["value"].clone());
                    }
                    None => clear.push(key),
                }
            }
            map.insert("clear".into(), serde_json::to_value(clear).unwrap());
            serde_json::from_value(serde_json::Value::Object(map)).map_err(|e| e.to_string())
        })
        .collect()
}

pub fn changed_live_outputs(doc: &Document, live: &OutputSettingsReply) -> bool {
    let Ok(base) = Document::parse(doc.original()) else {
        return false;
    };
    live.outputs.iter().any(|o| {
        fields().any(|(_, f)| {
            let a = resolved(doc, &o.name, f);
            let b = resolved(&base, &o.name, f);
            match (&a, &b) {
                (Some(a), Some(b)) => !skarn_settings::document::same_value(a, b),
                (None, None) => false,
                _ => true,
            }
        })
    })
}

/// The monitor `name` shows instead of being a screen of its own once `patches` are applied, by
/// the compositor's own rule: the one its `mirror` names, when that is another monitor that is
/// enabled and asks for no mirror itself.
pub fn mirrored(patches: &[ConfigureOutput], name: &str) -> Option<String> {
    let asks = |name: &str| {
        patches
            .iter()
            .find(|patch| patch.output == name && patch.enabled.unwrap_or(true))
            .map(|patch| patch.mirror.clone())
    };
    let source = asks(name)??;
    (source != name && asks(&source) == Some(None)).then_some(source)
}

/// Project valid draft values into the canvas without committing a half-typed number to TOML.
pub fn project(
    model: &skarn_settings::model::Model,
    live: &OutputSettingsReply,
    monitors: &mut [skarn_settings::monitors::Monitor],
) {
    let mut draft = model.clone();
    for name in std::iter::once("*").chain(monitors.iter().map(|m| m.name.as_str())) {
        for (index, _) in fields() {
            let field = field(&draft.document, index, name);
            if draft.drafts.contains_key(&field.id()) {
                let _ = draft.commit_field(&field, false);
            }
        }
    }
    if !changed_live_outputs(&draft.document, live) {
        return;
    }
    let Ok(patches) = patches(&draft.document, live) else {
        return;
    };
    let mut next_x = 0;
    for (patch, entry) in patches.iter().zip(&live.outputs) {
        let Some(monitor) = monitors.iter_mut().find(|m| m.name == entry.name) else {
            continue;
        };
        let modes = &entry.modes;
        let preferred = || modes.iter().find(|m| m.preferred).or(modes.first());
        let mode = match patch.mode.as_deref() {
            None | Some("preferred") => preferred(),
            Some("max") => modes.iter().max_by_key(|m| {
                (
                    i64::from(m.width) * i64::from(m.height),
                    m.refresh_mhz,
                    m.preferred,
                )
            }),
            Some(spec) => {
                let (size, hz) = spec
                    .split_once('@')
                    .map(|(s, h)| (s, h.parse::<f64>().ok()))
                    .unwrap_or((spec, None));
                let matching: Vec<_> = modes
                    .iter()
                    .filter(|m| format!("{}x{}", m.width, m.height) == size)
                    .collect();
                match hz {
                    Some(hz) => matching
                        .into_iter()
                        .min_by_key(|m| (f64::from(m.refresh_mhz) - hz * 1000.0).abs() as u64),
                    None => matching
                        .iter()
                        .find(|m| m.preferred)
                        .copied()
                        .or_else(|| matching.into_iter().max_by_key(|m| m.refresh_mhz)),
                }
            }
        };
        let Some(mode) = mode else {
            continue;
        };
        monitor.scale = patch.scale.unwrap_or(1.0);
        monitor.transform = patch.transform.clone().unwrap_or_else(|| "normal".into());
        monitor.enabled = patch.enabled.unwrap_or(true);
        monitor.mirror = mirrored(&patches, &entry.name);
        if let Some((size, _)) = skarn_settings::geometry::logical_size(
            [mode.width, mode.height],
            monitor.scale,
            &monitor.transform,
        ) {
            let [x, y] = patch.position.unwrap_or([next_x, 0]);
            monitor.rect = Some(skarn_settings::geometry::Rect {
                x,
                y,
                width: size[0],
                height: size[1],
            });
            if monitor.enabled && monitor.mirror.is_none() {
                next_x = next_x.max(x.saturating_add(size[0]));
            }
            monitor.mode = format!(
                "{}x{} @ {:.3} Hz",
                mode.width,
                mode.height,
                f64::from(mode.refresh_mhz) / 1000.0
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skarn_ipc::request::OutputSettings;
    use skarn_settings::model::Model;

    #[test]
    fn an_explicit_builtin_value_overrides_a_different_wildcard_default() {
        let mut model = Model::new("# retained\n[outputs.\"*\"]\nhdr = \"on\"\nbrightness = 0.6\n[outputs.\"DP.1\"]\nscale = 1.5 # local\n").unwrap();
        let index = fields().find(|(_, f)| f.path[2] == "hdr").unwrap().0;
        let local = field(&model.document, index, "DP.1");
        model.edit(&local, "off".into());
        model.commit_field(&local, false).unwrap();
        assert_eq!(
            model
                .document
                .value(&key_path(&["outputs", "DP.1", "hdr"]))
                .unwrap()
                .as_str(),
            Some("off")
        );
        model.commit_field(&local, true).unwrap();
        assert!(model
            .document
            .value(&key_path(&["outputs", "DP.1", "hdr"]))
            .is_none());
        let live = OutputSettingsReply {
            outputs: vec![OutputSettings {
                name: "DP.1".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let patches = patches(&model.document, &live).unwrap();
        assert_eq!(patches[0].hdr.as_deref(), Some("on"));
        assert_eq!(patches[0].brightness, Some(0.6));
        assert_eq!(patches[0].scale, Some(1.5));
        assert!(patches[0].clear.contains(&"max_fall".into()));
        assert!(patches[0].clear.contains(&"mirror".into()), "no mirror asked for: none kept");
        assert!(model.document.text().contains("# local"));
    }

    /// The canvas shows a monitor as a mirror by the rule the compositor decides it with.
    #[test]
    fn a_monitor_mirrors_one_that_is_enabled_and_asks_for_no_mirror() {
        let live = OutputSettingsReply {
            outputs: ["DP-1", "HDMI-A-1", "HDMI-A-2"]
                .into_iter()
                .map(|name| OutputSettings {
                    name: name.into(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        let of = |text: &str| {
            let patches = patches(&Document::parse(text).unwrap(), &live).unwrap();
            ["DP-1", "HDMI-A-1", "HDMI-A-2"].map(|name| mirrored(&patches, name))
        };
        assert_eq!(of(""), [None, None, None]);
        assert_eq!(
            of("[outputs.HDMI-A-1]\nmirror = \"DP-1\"\n"),
            [None, Some("DP-1".into()), None]
        );
        // Not itself, not a monitor that is off or unknown, not a mirror, and no ring.
        assert_eq!(of("[outputs.HDMI-A-1]\nmirror = \"HDMI-A-1\"\n"), [None, None, None]);
        assert_eq!(
            of("[outputs.DP-1]\nenabled = false\n[outputs.HDMI-A-1]\nmirror = \"DP-1\"\n"),
            [None, None, None]
        );
        assert_eq!(of("[outputs.HDMI-A-1]\nmirror = \"DP-9\"\n"), [None, None, None]);
        assert_eq!(
            of("[outputs.HDMI-A-1]\nmirror = \"DP-1\"\n[outputs.HDMI-A-2]\nmirror = \"HDMI-A-1\"\n"),
            [None, Some("DP-1".into()), None]
        );
        assert_eq!(
            of("[outputs.HDMI-A-1]\nmirror = \"DP-1\"\n[outputs.DP-1]\nmirror = \"HDMI-A-1\"\n"),
            [None, None, None]
        );
    }
}
