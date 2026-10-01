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

#[test]
fn ordered_rule_lists_rebase_atomically_and_conflicts_can_keep_either_side() {
    use skarn_settings::{document::key_path, rules};
    let source = "[input]\naccel_speed = 0.0\n[[window_rule]]\napp_id = 'one'\nopacity = 0.9\n[[window_rule]]\napp_id = 'two'\nopacity = 0.8\n";
    let mut model = Model::new(source).unwrap();
    model
        .transaction(|doc| rules::move_rule(doc, "window_rule", 1, 0))
        .unwrap();
    model
        .rebase(&source.replace("accel_speed = 0.0", "accel_speed = 0.3"))
        .unwrap();
    assert!(model.conflicts.is_empty());
    assert!(
        model.document.text().find("'two'").unwrap() < model.document.text().find("'one'").unwrap()
    );
    model
        .rebase(&source.replace("app_id = 'one'", "app_id = 'external'"))
        .unwrap();
    assert!(model.conflicts.contains("window_rule"));
    let mut group = field("window_rule.{rule}.app_id").clone();
    group.path = vec!["window_rule".into()];
    model.resolve_conflict(&group, false).unwrap();
    assert!(model.conflicts.is_empty());
    assert!(model.document.text().contains("'external'"));
    assert!(!model.document.text().contains("'one'"));
    assert_eq!(
        model
            .document
            .value(&key_path(&["window_rule"]))
            .unwrap()
            .as_array_of_tables()
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn partial_rule_drafts_conflict_with_external_reordering_instead_of_changing_identity() {
    let source = "[[window_rule]]\napp_id = 'one'\nopacity = 0.9\n[[window_rule]]\napp_id = 'two'\nopacity = 0.8\n";
    let mut model = Model::new(source).unwrap();
    let mut edit = field("window_rule.{rule}.opacity").clone();
    edit.path[1] = "0".into();
    model.edit(&edit, "-".into());
    model
        .rebase(&source.replace("app_id = 'one'", "app_id = 'replacement'"))
        .unwrap();
    assert!(model.conflicts.contains("window_rule"));
    assert_eq!(model.field_text(&edit), "-");
    let mut group = edit.clone();
    group.path = vec!["window_rule".into()];
    model.resolve_conflict(&group, false).unwrap();
    assert!(model.drafts.is_empty());
    assert_eq!(model.field_text(&edit), "0.9");
}

#[test]
fn inline_rule_arrays_remain_editable_and_keep_their_original_style() {
    use skarn_settings::{
        document::{key_path, Segment},
        rules,
    };
    let mut model = Model::new(
        "# header\nwindow_rule = [{app_id='one', opacity=0.9}, {app_id='two'}] # inline list\n",
    )
    .unwrap();
    assert_eq!(rules::count(&model.document, "window_rule"), 2);
    model
        .transaction(|doc| rules::move_rule(doc, "window_rule", 1, 0))
        .unwrap();
    model
        .transaction(|doc| {
            rules::add(doc, "window_rule")?;
            Ok(())
        })
        .unwrap();
    let mut field = field("window_rule.{rule}.app_id").clone();
    field.path[1] = "2".into();
    model.edit(&field, "'three'".into());
    model.commit_field(&field, false).unwrap();
    assert!(model.document.text().contains("# inline list"));
    assert!(model.document.text().contains("window_rule = ["));
    let path = vec![
        Segment::Key("window_rule".into()),
        Segment::Index(0),
        Segment::Key("app_id".into()),
    ];
    assert_eq!(model.document.value(&path).unwrap().as_str(), Some("two"));
    assert_eq!(
        model
            .document
            .value(&key_path(&["window_rule"]))
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        3
    );
}
