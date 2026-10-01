use skarn_settings::{model::Model, schema};

fn field(id: &str) -> &'static schema::Field {
    schema::fields().iter().find(|f| f.id() == id).unwrap()
}

#[test]
fn resetting_to_a_default_removes_the_override_and_preserves_comment() {
    let mut model = Model::new("[input]\naccel_speed = 0.5 # precision\n").unwrap();
    model.edit(field("input.accel_speed"), "0.0".into());
    model
        .commit_field(field("input.accel_speed"), false)
        .unwrap();
    assert!(!model.document.text().contains("accel_speed"));
    assert!(model.document.text().contains("# precision"));
    model.undo();
    assert!(model.document.text().contains("0.5"));
    model.redo();
    assert!(!model.document.text().contains("accel_speed"));
}

#[test]
fn disjoint_external_edits_merge_and_conflicts_need_a_choice() {
    let mut model =
        Model::new("# original\n[input]\naccel_speed = 0.1\nvirtual_devices = true\n").unwrap();
    model.edit(field("input.accel_speed"), "0.2".into());
    model
        .commit_field(field("input.accel_speed"), false)
        .unwrap();
    model
        .rebase("# external\n[input]\naccel_speed = 0.1\nvirtual_devices = false\n")
        .unwrap();
    assert!(model.conflicts.is_empty());
    assert!(model.document.text().contains("# external"));
    assert!(model.document.text().contains("accel_speed = 0.2"));
    assert!(model.document.text().contains("virtual_devices = false"));
    model
        .rebase("# newest\n[input]\naccel_speed = 0.7\nvirtual_devices = false\n")
        .unwrap();
    assert!(model.conflicts.contains("input.accel_speed"));
    model
        .resolve_conflict(field("input.accel_speed"), false)
        .unwrap();
    assert!(model.conflicts.is_empty());
    assert_eq!(model.field_text(field("input.accel_speed")), "0.7");
}

#[test]
fn partial_and_out_of_range_input_is_retained_without_corrupting_the_document() {
    let mut model = Model::new("").unwrap();
    for text in ["-", "2.0", "nan"] {
        model.edit(field("input.accel_speed"), text.into());
        assert!(model
            .commit_field(field("input.accel_speed"), false)
            .is_err());
        assert_eq!(model.field_text(field("input.accel_speed")), text);
        assert_eq!(model.document.text(), "");
    }
}

#[test]
fn bindings_are_atomic_during_rebase_and_descriptions_survive_disjoint_edits() {
    use skarn_settings::document::key_path;
    let source = "[binds]\n\"Super+T\" = { spawn = \"kitty\" }\n[input]\naccel_speed = 0.1\n";
    let mut model = Model::new(source).unwrap();
    model
        .transaction(|doc| {
            doc.set(
                &key_path(&["binds", "Super+T"]),
                Some("close-window".into()),
            )?;
            doc.set_description(&key_path(&["binds", "Super+t"]), "Custom label")
        })
        .unwrap();
    model
        .rebase(&source.replace("accel_speed = 0.1", "accel_speed = 0.2"))
        .unwrap();
    assert!(model.conflicts.is_empty());
    assert!(model.document.text().contains("accel_speed = 0.2"));
    assert_eq!(
        model
            .document
            .description(&key_path(&["binds", "Super+t"]))
            .as_deref(),
        Some("Custom label")
    );
    model.rebase(&source.replace("kitty", "foot")).unwrap();
    assert!(model.conflicts.contains("binds.Super+T"));
}

#[test]
fn a_new_dynamic_draft_detects_an_external_edit_to_the_same_connector_field() {
    let mut model = Model::new("").unwrap();
    let mut field = schema::fields()
        .iter()
        .find(|f| f.id() == "outputs.{output}.scale")
        .unwrap()
        .clone();
    field.path[1] = "DP.1".into();
    model.edit(&field, "1.5".into());
    model.rebase("[outputs.\"DP.1\"]\nscale = 2.0\n").unwrap();
    assert!(model.conflicts.contains("outputs.DP.1.scale"));
    model.resolve_conflict(&field, false).unwrap();
    assert_eq!(model.field_text(&field), "2.0");
}

#[test]
fn union_strings_remain_toml_and_dynamic_workspace_drafts_are_resolved() {
    let mut model = Model::new("[panel]\noutputs = 'all'\n").unwrap();
    let field = field("panel.outputs");
    assert_eq!(model.field_text(field), "'all'");
    model.edit(field, "[\"DP.1\"]".into());
    model.commit_field(field, false).unwrap();
    let mut field = schema::fields()
        .iter()
        .find(|f| f.id() == "workspaces.rules.{workspace}.output")
        .unwrap()
        .clone();
    field.path[2] = "special:dev.tools".into();
    model.edit(&field, "DP.1".into());
    let drafts = model.draft_fields();
    assert_eq!(drafts.len(), 1);
    assert_eq!(drafts[0].path, field.path);
    model.commit_field(&drafts[0], false).unwrap();
    assert_eq!(model.field_text(&field), "DP.1");
}
