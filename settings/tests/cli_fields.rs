//! Run the real compositor CLI over files produced by the same Model commit path as the GUI.
//! Opt in with an explicit binary; the CLI never starts a Wayland/DRM session or executes binds.
use skarn_settings::{
    document::key_path,
    model::Model,
    schema::{self, Kind},
};

#[test]
fn every_generated_field_boundary_passes_the_real_validator() {
    let Some(binary) = std::env::var_os("SKARN_TEST_VALIDATOR") else {
        return;
    };
    assert!(
        std::path::Path::new(&binary).is_absolute(),
        "validator must be explicit"
    );
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("candidate.toml");
    let mut checked = 0;
    for template in schema::fields() {
        let mut field = template.clone();
        for part in &mut field.path {
            *part = match part.as_str() {
                "{output}" => "TEST",
                "{rule}" => "0",
                "{workspace}" => "3",
                "{kind}" => "bar",
                "{chord}" => "Super+Ctrl+Alt+Shift+F10",
                other => other,
            }
            .into();
        }
        let mut values = vec![template.sample.clone()];
        values.extend(template.default.iter().cloned());
        values.extend(
            template
                .choices
                .iter()
                .map(|v| toml_edit::Value::from(v.as_str()).to_string()),
        );
        values.extend([template.min, template.max].into_iter().flatten().map(|n| {
            if field.kind == Kind::Integer {
                (n as i64).to_string()
            } else {
                format!("{n:?}")
            }
        }));
        values.sort();
        values.dedup();
        for value in values {
            let mut model = Model::new("# hand-written header\n").unwrap();
            if skarn_settings::rules::TABLES.contains(&field.path[0].as_str()) {
                skarn_settings::rules::add(&mut model.document, &field.path[0]).unwrap();
            }
            let companion = match template.id().as_str() {
                "panel.weather.latitude" => Some(("weather", "longitude", 0.)),
                "panel.weather.longitude" => Some(("weather", "latitude", 0.)),
                "panel.notifications.toast_max_seconds" => {
                    Some(("notifications", "toast_min_seconds", 1.))
                }
                "panel.notifications.toast_min_seconds" => {
                    Some(("notifications", "toast_max_seconds", 300.))
                }
                _ => None,
            };
            if let Some((table, key, value)) = companion {
                model
                    .document
                    .set(&key_path(&["panel", table, key]), Some(value.into()))
                    .unwrap();
            }
            let literal: toml_edit::Value = value.parse().unwrap();
            let text = match field.kind {
                Kind::String | Kind::Color | Kind::Font | Kind::Path | Kind::Chord | Kind::Enum => {
                    literal.as_str().unwrap().to_owned()
                }
                _ => value.clone(),
            };
            model.edit(&field, text);
            model.commit_field(&field, false).unwrap();
            for reset in [false, true] {
                if reset {
                    model.commit_field(&field, true).unwrap();
                    if let Some(("weather", key, _)) = companion {
                        model
                            .document
                            .set(&key_path(&["panel", "weather", key]), None)
                            .unwrap();
                    }
                }
                let source = model.document.text();
                assert!(source.contains("# hand-written header"));
                std::fs::write(&path, &source).unwrap();
                let result = std::process::Command::new(&binary)
                    .arg("--check-config")
                    .arg(&path)
                    .env_remove("DISPLAY")
                    .env_remove("WAYLAND_DISPLAY")
                    .env_remove("SKARN_SOCKET")
                    .stdin(std::process::Stdio::null())
                    .output()
                    .unwrap();
                assert!(
                    result.status.success(),
                    "{} = {value}, reset={reset}:\n{}\n{}\n{source}",
                    template.id(),
                    String::from_utf8_lossy(&result.stdout),
                    String::from_utf8_lossy(&result.stderr)
                );
                checked += 1;
            }
        }
    }
    println!(
        "Validated {checked} generated files across {} fields",
        schema::fields().len()
    );
}
