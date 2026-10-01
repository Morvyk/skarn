//! Ordered rule edits retain each table's comments and formatting. TOML table positions are
//! formatting metadata: moving only vector entries would silently serialize the old order.
use crate::document::{key_path, Document};
use toml_edit::{ArrayOfTables, Item, Table};

pub const TABLES: &[&str] = &["window_rule", "layer_rule", "panel_rule"];
pub fn count(doc: &Document, table: &str) -> usize {
    doc.value(&key_path(&[table])).map_or(0, |item| {
        item.as_array_of_tables()
            .map(ArrayOfTables::len)
            .or_else(|| item.as_array().map(toml_edit::Array::len))
            .unwrap_or(0)
    })
}
pub fn add(doc: &mut Document, table: &str) -> Result<usize, String> {
    if !TABLES.contains(&table) {
        return Err("Unknown rule table".into());
    }
    if TABLES.iter().map(|t| count(doc, t)).sum::<usize>() >= 256 {
        return Err("Skarn accepts at most 256 effect rules".into());
    }
    let index = count(doc, table);
    doc.edit_item(&key_path(&[table]), |item| {
        if item.is_none() {
            *item = Item::ArrayOfTables(ArrayOfTables::new());
        }
        if let Some(array) = item.as_array_mut() {
            array.push(toml_edit::InlineTable::new());
        } else {
            item.as_array_of_tables_mut()
                .ok_or("Rules must be an array of tables")?
                .push(Table::new());
        }
        Ok(())
    })?;
    Ok(index)
}
pub fn remove(doc: &mut Document, table: &str, index: usize) -> Result<(), String> {
    let mut comments = String::new();
    doc.edit_item(&key_path(&[table]), |item| {
        if let Some(array) = item.as_array_mut() {
            let value = array.get(index).ok_or("The rule no longer exists")?;
            comments = crate::document::item_comments(&Item::Value(value.clone()));
            array.remove(index);
            return Ok(());
        }
        let rules = item
            .as_array_of_tables_mut()
            .ok_or("The rules no longer exist")?;
        let rule = rules.get(index).ok_or("The rule no longer exists")?;
        comments = crate::document::item_comments(&Item::Table(rule.clone()));
        rules.remove(index);
        if let Some(next) = rules.iter_mut().next() {
            let prefix = next
                .decor()
                .prefix()
                .and_then(|s| s.as_str())
                .unwrap_or("")
                .to_owned();
            next.decor_mut().set_prefix(format!("{comments}{prefix}"));
            comments.clear();
        }
        Ok(())
    })?;
    if !comments.is_empty() {
        doc.edit_item(&[], |item| {
            let root = item.as_table_mut().ok_or("Missing root table")?;
            let prefix = root
                .decor()
                .prefix()
                .and_then(|s| s.as_str())
                .unwrap_or("")
                .to_owned();
            root.decor_mut().set_prefix(format!("{comments}{prefix}"));
            Ok(())
        })?;
    }
    Ok(())
}
pub fn move_rule(doc: &mut Document, table: &str, from: usize, to: usize) -> Result<(), String> {
    doc.edit_item(&key_path(&[table]), |item| {
        if let Some(array) = item.as_array_mut() {
            if from >= array.len() || to >= array.len() {
                return Err("The rule no longer exists".into());
            }
            let value = array.remove(from);
            array.insert_formatted(to, value);
            return Ok(());
        }
        let rules = item
            .as_array_of_tables_mut()
            .ok_or("The rules no longer exist")?;
        if from >= rules.len() || to >= rules.len() {
            return Err("The rule no longer exists".into());
        }
        if from == to {
            return Ok(());
        }
        let mut positions: Vec<_> = rules.iter().map(Table::position).collect();
        positions.sort_by_key(|position| position.unwrap_or(isize::MAX));
        let moved = rules.get(from).unwrap().clone();
        rules.remove(from);
        rules.insert(to, moved);
        for (rule, position) in rules.iter_mut().zip(positions) {
            clear_positions(rule);
            rule.set_position(position);
        }
        Ok(())
    })
}
/// Children inherit their owning rule's position, preventing `[rule.exclude]` from ending up
/// under a different array element after reorder or after copying a rule list during rebase.
pub fn clear_positions(table: &mut Table) {
    table.set_position(None);
    for (_, item) in table.iter_mut() {
        if let Some(table) = item.as_table_mut() {
            clear_positions(table);
        } else if let Some(array) = item.as_array_of_tables_mut() {
            for table in array.iter_mut() {
                clear_positions(table);
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::Segment;
    #[test]
    fn moving_a_rule_moves_its_exclusion_and_comments_with_it() {
        let source = "# header\n[[window_rule]] # first\napp_id = 'one' # keep inline\n[window_rule.exclude]\ntitle = 'skip one'\n\n[input]\naccel_speed = 0.25 # untouched\n\n[[window_rule]] # second\napp_id = 'two'\n[window_rule.exclude]\ntitle = 'skip two'\n";
        let mut doc = Document::parse(source).unwrap();
        move_rule(&mut doc, "window_rule", 1, 0).unwrap();
        let reparsed = Document::parse(&doc.text()).unwrap();
        for (index, id, title) in [(0, "two", "skip two"), (1, "one", "skip one")] {
            let mut path = key_path(&["window_rule"]);
            path.push(Segment::Index(index));
            path.push(Segment::Key("app_id".into()));
            assert_eq!(reparsed.value(&path).unwrap().as_str(), Some(id));
            path.pop();
            path.extend(key_path(&["exclude", "title"]));
            assert_eq!(reparsed.value(&path).unwrap().as_str(), Some(title));
        }
        assert!(doc
            .text()
            .contains("[input]\naccel_speed = 0.25 # untouched"));
        assert!(doc.text().contains("app_id = 'one' # keep inline"));
        assert!(doc.text().contains("[[window_rule]] # second"));
        assert_eq!(add(&mut doc, "window_rule").unwrap(), 2);
        remove(&mut doc, "window_rule", 1).unwrap();
        assert_eq!(count(&doc, "window_rule"), 2);
        assert_eq!(
            count(&Document::parse(&doc.text()).unwrap(), "window_rule"),
            2
        );
    }
}
