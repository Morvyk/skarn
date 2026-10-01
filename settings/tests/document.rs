//! Real temporary files exercise the transaction, with an injected validator. No test
//! starts a compositor, connects to a display or reads the user's config.

use skarn_settings::document::{key_path, Document, SaveError, SaveSession};
use std::fs;

#[test]
fn a_single_edit_keeps_comments_quoting_order_and_other_tables() {
    let source = "# my desktop\n[general]\nrepeat_rate = 25 # keyboard\n\n# my display\n[outputs.\"DP.1\"]\nscale = 1.5 # sharp\nmode = '3840x2160@144'\n";
    let mut doc = Document::parse(source).unwrap();
    assert_eq!(doc.text(), source);
    doc.set(&key_path(&["outputs", "DP.1", "scale"]), Some(2.0.into()))
        .unwrap();
    assert_eq!(doc.text(), source.replace("scale = 1.5", "scale = 2.0"));
}

#[test]
fn reset_removes_a_key_but_retains_its_comments() {
    let mut doc = Document::parse(
        "[input]\n# precision\naccel_speed = 0.3 # slow\nvirtual_devices = false\n",
    )
    .unwrap();
    doc.set(&key_path(&["input", "accel_speed"]), None).unwrap();
    let text = doc.text();
    assert!(!text.contains("accel_speed"));
    assert!(
        text.contains("# precision") && text.contains("# slow"),
        "{text}"
    );
    assert!(text.contains("virtual_devices = false"));
    assert!(Document::parse(&text).is_ok());
}

#[test]
fn reset_last_key_and_missing_key_preserve_a_parseable_document() {
    let mut doc = Document::parse("# hello\n[input]\naccel_speed = 0.3 # slow\n").unwrap();
    doc.set(&key_path(&["input", "accel_speed"]), None).unwrap();
    assert!(doc.text().contains("# slow"));
    assert!(doc.text().contains("# hello"));
    assert!(Document::parse(&doc.text()).is_ok());
    let before = doc.text();
    doc.set(&key_path(&["outputs", "DP-1", "scale"]), None)
        .unwrap();
    assert_eq!(doc.text(), before);
}

#[test]
fn edits_inline_tables_and_does_not_panic_on_scalar_parents() {
    let mut doc =
        Document::parse("general = { repeat_rate = 25, repeat_delay = 600 }\ninput = false\n")
            .unwrap();
    doc.set(&key_path(&["general", "repeat_rate"]), Some(30.into()))
        .unwrap();
    assert!(doc.text().contains("repeat_delay = 600"));
    assert!(doc
        .set(&key_path(&["input", "accel_speed"]), Some(0.1.into()))
        .is_err());
}

#[test]
fn validation_rejection_leaves_no_backup_or_temporary_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    fs::write(&path, "# original\n").unwrap();
    let mut save = SaveSession::open(path.clone()).unwrap();
    assert_eq!(
        save.save(b"bad", |_| Err("line 1".into())).unwrap_err(),
        SaveError::Validation("line 1".into())
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), "# original\n");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn save_is_atomic_and_only_the_first_write_is_backed_up() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    fs::write(&path, "# original\n").unwrap();
    let mut save = SaveSession::open(path.clone()).unwrap();
    save.save(b"[input]\naccel_speed = 0.2\n", |candidate| {
        assert_eq!(candidate.parent(), path.parent());
        assert_eq!(fs::read_to_string(&path).unwrap(), "# original\n");
        assert!(fs::read_to_string(candidate).unwrap().contains("0.2"));
        Ok("accepted".into())
    })
    .unwrap();
    save.save(b"[input]\naccel_speed = 0.4\n", |_| Ok(String::new()))
        .unwrap();
    assert!(fs::read_to_string(&path).unwrap().contains("0.4"));
    assert_eq!(
        fs::read_to_string(dir.path().join("config.toml.bak")).unwrap(),
        "# original\n"
    );
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[test]
fn an_edit_during_validation_is_not_overwritten() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    fs::write(&path, "# base\n").unwrap();
    let mut save = SaveSession::open(path.clone()).unwrap();
    let result = save.save(b"# settings\n", |_| {
        fs::write(&path, "# external\n").unwrap();
        Ok(String::new())
    });
    assert_eq!(result.unwrap_err(), SaveError::Conflict);
    assert_eq!(fs::read_to_string(&path).unwrap(), "# external\n");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn no_op_never_calls_validator_or_creates_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let mut save = SaveSession::open(path).unwrap();
    save.save(b"", |_| panic!("no-op validator")).unwrap();
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn missing_file_is_created_and_symlink_target_is_preserved() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("real.toml");
    let mut save = SaveSession::open(target.clone()).unwrap();
    save.save(b"# first\n", |_| Ok(String::new())).unwrap();
    assert_eq!(fs::read(dir.path().join("real.toml.bak")).unwrap(), b"");
    let link = dir.path().join("config.toml");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let mut save = SaveSession::open(link.clone()).unwrap();
    save.save(b"# second\n", |_| Ok(String::new())).unwrap();
    assert!(link.is_symlink());
    assert_eq!(fs::read_to_string(target).unwrap(), "# second\n");
}

#[test]
fn unicode_multiline_dotted_keys_and_crlf_are_untouched_outside_the_edit() {
    for newline in ["\n", "\r\n"] {
        let source = "# blåbär\n[general]\nxkb_layout = '''se,us''' # tangentbord\nrepeat_rate = 25\n[outputs.\"DP.1\"]\nposition = [\n  0, # left\n  0,\n]\n".replace('\n', newline);
        let mut doc = Document::parse(&source).unwrap();
        assert_eq!(doc.text(), source);
        doc.set(&key_path(&["general", "repeat_rate"]), Some(30.into()))
            .unwrap();
        assert_eq!(
            doc.text(),
            source.replace("repeat_rate = 25", "repeat_rate = 30")
        );
    }
}

#[test]
fn permissions_survive_and_concurrent_settings_instances_conflict() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    fs::write(&path, "# first\n").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
    let mut a = SaveSession::open(path.clone()).unwrap();
    let mut b = SaveSession::open(path.clone()).unwrap();
    a.save(b"# second\n", |_| {
        assert!(matches!(
            b.save(b"# other\n", |_| Ok(String::new())),
            Err(SaveError::Io(_))
        ));
        Ok(String::new())
    })
    .unwrap();
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o640
    );
    assert_eq!(
        b.save(b"# third\n", |_| panic!("stale base")).unwrap_err(),
        SaveError::Conflict
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), "# second\n");
}

#[test]
fn a_candidate_changed_during_validation_is_never_committed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    fs::write(&path, "# base\n").unwrap();
    let mut save = SaveSession::open(path.clone()).unwrap();
    let result = save.save(b"# wanted\n", |candidate| {
        fs::write(candidate, "# replaced during validation\n").unwrap();
        Ok(String::new())
    });
    assert_eq!(result.unwrap_err(), SaveError::Conflict);
    assert_eq!(fs::read_to_string(path).unwrap(), "# base\n");
}

#[test]
fn prepared_save_keeps_file_unchanged_and_checks_the_lease_at_rename() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    fs::write(&path, "# baseline\n").unwrap();
    let mut save = SaveSession::open(path.clone()).unwrap();
    let prepared = save
        .prepare(b"# candidate\n", |_| Ok("validated".into()))
        .unwrap();
    assert_eq!(prepared.bytes(), b"# candidate\n");
    assert_eq!(fs::read(&path).unwrap(), b"# baseline\n");
    assert_eq!(prepared.report(), "validated");
    let result = save.commit(prepared, || Err("connection lost".into()));
    assert_eq!(
        result.unwrap_err(),
        SaveError::Validation("connection lost".into())
    );
    assert_eq!(fs::read(&path).unwrap(), b"# baseline\n");
    assert!(!dir.path().join("config.toml.settings-lock").exists());
    let prepared = save
        .prepare(b"# candidate\n", |_| Ok(String::new()))
        .unwrap();
    fs::write(&path, "# external while previewing\n").unwrap();
    assert_eq!(
        save.commit(prepared, || panic!("conflict first"))
            .unwrap_err(),
        SaveError::Conflict
    );
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "# external while previewing\n"
    );
}

#[test]
fn renaming_a_quoted_binding_preserves_order_comments_and_mixed_newlines() {
    use skarn_settings::document::{key_path, Document};
    let source = "# heading\r\n[binds]\r\n# terminal\r\n'Super+Return' = { spawn = 'kitty' } # note\r\n'Alt+F4' = 'close-window'\n";
    let mut doc = Document::parse(source).unwrap();
    doc.rename_key(&key_path(&["binds"]), "Super+Return", "Super+T")
        .unwrap();
    let expected = source.replace("'Super+Return'", "\"Super+T\"");
    assert_eq!(doc.text(), expected);
    assert!(doc
        .rename_key(&key_path(&["binds"]), "Super+T", "Alt+F4")
        .is_err());
    assert_eq!(doc.text(), expected);
    doc.set_description(&key_path(&["binds", "Super+t"]), "My terminal")
        .unwrap();
    assert_eq!(
        doc.description(&key_path(&["binds", "Super+t"])).as_deref(),
        Some("My terminal")
    );
    doc.set_description(&key_path(&["binds", "Super+t"]), "")
        .unwrap();
    assert_eq!(doc.text(), expected);
}

#[test]
fn replacing_an_existing_value_keeps_key_quoting_and_its_leading_comment() {
    use skarn_settings::document::{key_path, Document};
    let mut doc =
        Document::parse("[binds]\n# keep this\n'Super+Q' = 'close-window' # trailing\n").unwrap();
    doc.set(
        &key_path(&["binds", "Super+Q"]),
        Some("toggle-fullscreen".into()),
    )
    .unwrap();
    assert_eq!(
        doc.text(),
        "[binds]\n# keep this\n'Super+Q' = \"toggle-fullscreen\" # trailing\n"
    );
}

#[test]
fn diagnostic_paths_preserve_quoted_keys_and_rule_indices() {
    let source =
        "[outputs.\"DP.1\"]\nscale = 1.5\n[[window_rule]]\napp_id = 'test'\nopacity = 0.8\n";
    let doc = Document::parse(source).unwrap();
    assert_eq!(doc.path_at(2, 9).unwrap(), ["outputs", "DP.1", "scale"]);
    assert_eq!(doc.path_at(5, 11).unwrap(), ["window_rule", "0", "opacity"]);
    assert_eq!(doc.path_at(4, 1).unwrap(), ["window_rule", "0", "app_id"]);
}
