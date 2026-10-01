//! The example file is a second independent inventory, including its commented
//! optional keys. New settings must have metadata even when no default serialises them.

use skarn_settings::schema;
use toml_edit::{DocumentMut, Item};

fn covered(path: &[String]) -> bool {
    schema::fields().iter().any(|field| {
        field.path.len() == path.len()
            && field
                .path
                .iter()
                .zip(path)
                .all(|(spec, key)| spec.starts_with('{') || spec == key)
    })
}

fn walk(item: &Item, path: &mut Vec<String>) {
    if covered(path) {
        return;
    }
    if let Some(table) = item.as_table_like() {
        for (key, value) in table.iter() {
            path.push(key.into());
            walk(value, path);
            path.pop();
        }
    } else if let Some(array) = item.as_array_of_tables() {
        for table in array.iter() {
            path.push("{rule}".into());
            walk(&Item::Table(table.clone()), path);
            path.pop();
        }
    } else {
        panic!(
            "config.example.toml field {} has no settings control",
            path.join(".")
        );
    }
}

fn header_path(doc: &DocumentMut) -> Vec<String> {
    let mut item = doc.as_item();
    let mut path = Vec::new();
    loop {
        if let Some(table) = item.as_table_like() {
            if table.len() != 1 {
                break;
            }
            let (key, value) = table.iter().next().unwrap();
            path.push(key.into());
            item = value;
        } else if item.is_array_of_tables() {
            path.push("{rule}".into());
            break;
        } else {
            break;
        }
    }
    path
}

#[test]
fn the_example_has_no_setting_missing_from_the_gui_inventory() {
    let example = include_str!("../../config.example.toml");
    let doc = example.parse::<DocumentMut>().unwrap();
    walk(doc.as_item(), &mut Vec::new());
    let mut table = Vec::new();
    for line in example.lines() {
        let line = line.trim();
        let candidate = line.strip_prefix('#').unwrap_or(line).trim();
        if candidate.starts_with('[') {
            if let Ok(header) = candidate.parse::<DocumentMut>() {
                table = header_path(&header);
            }
        } else if candidate.contains('=') {
            if let Ok(value) = candidate.parse::<DocumentMut>() {
                if value.len() == 1 {
                    let (key, _) = value.iter().next().unwrap();
                    // Binding examples in prose explicitly say to add them to [binds].
                    if (candidate.starts_with('"') || candidate.starts_with('\''))
                        && table.first().map(String::as_str) != Some("binds")
                    {
                        continue;
                    }
                    let mut path = table.clone();
                    path.push(key.into());
                    if !table.is_empty() {
                        walk(value.get(key).unwrap(), &mut path);
                    }
                }
            }
        }
    }
}
