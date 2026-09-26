//! `docs/IPC.md` documents the whole wire: every method, action, event, topic, class and error
//! code this crate knows has a row in the matching section's tables. A name added to the crate
//! without a row there fails here, so the reference cannot fall behind the code.

use std::collections::BTreeSet;

use skarn_ipc::event::Topic;
use skarn_ipc::{Action, Class, ErrorCode, Event, Request};

fn document() -> String {
    let path = format!("{}/../docs/IPC.md", env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(&path).unwrap_or_else(|err| panic!("{path}: {err}"))
}

/// The text of the `## heading` section: up to the next `## ` heading.
fn section<'a>(doc: &'a str, heading: &str) -> &'a str {
    let start = doc
        .find(&format!("\n## {heading}\n"))
        .unwrap_or_else(|| panic!("docs/IPC.md has no `## {heading}` section"));
    let body = &doc[start + 1..];
    let end = body[3..].find("\n## ").map_or(body.len(), |at| at + 3);
    &body[..end]
}

/// The `code` spans in the first cell of every table row of `text`: the names a table lists.
fn listed(text: &str) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for line in text.lines() {
        let Some(row) = line.strip_prefix('|') else { continue };
        let first = row.split('|').next().unwrap_or_default();
        names.extend(first.split('`').skip(1).step_by(2).map(str::to_owned));
    }
    names
}

/// Every name of `names` is listed in the first column of a table of `## heading`.
fn assert_listed<'a>(doc: &str, heading: &str, what: &str, names: impl IntoIterator<Item = &'a str>) {
    let listed = listed(section(doc, heading));
    let missing: Vec<&str> = names.into_iter().filter(|name| !listed.contains(*name)).collect();
    assert!(
        missing.is_empty(),
        "docs/IPC.md (`## {heading}`) has no table row for the {what} {missing:?}"
    );
}

#[test]
fn every_method_has_a_row() {
    assert_listed(&document(), "Methods", "methods", Request::METHODS.iter().copied());
}

#[test]
fn every_action_and_alias_has_a_row() {
    let doc = document();
    assert_listed(&doc, "Actions", "actions", Action::NAMES.iter().copied());
    assert_listed(
        &doc,
        "Actions",
        "aliases",
        Action::ALIASES.iter().map(|(alias, _)| *alias),
    );
}

#[test]
fn every_event_and_topic_has_a_row() {
    let doc = document();
    assert_listed(&doc, "The event stream", "events", Event::NAMES.iter().copied());
    assert_listed(
        &doc,
        "The event stream",
        "topics",
        Topic::ALL.iter().map(|topic| topic.as_str()),
    );
}

#[test]
fn every_error_code_and_class_has_a_row() {
    let doc = document();
    assert_listed(
        &doc,
        "Error codes",
        "error codes",
        ErrorCode::ALL.iter().map(|code| code.as_str()),
    );
    assert_listed(
        &doc,
        "Security",
        "classes",
        Class::ALL.iter().map(|class| class.as_str()),
    );
}

#[test]
fn the_documented_version_is_the_crates() {
    let version = format!("protocol {}.{}", skarn_ipc::PROTOCOL.major, skarn_ipc::PROTOCOL.minor);
    let doc = document();
    let changes = section(&doc, "Versions and changes");
    assert!(
        changes.contains(&format!("**{version}**")),
        "docs/IPC.md does not say it is {version}"
    );
    let row = format!("| {}.{} |", skarn_ipc::PROTOCOL.major, skarn_ipc::PROTOCOL.minor);
    assert!(
        changes.contains(&row),
        "docs/IPC.md's Changes table has no row for {version}"
    );
}

#[test]
fn a_missing_row_is_found() {
    let doc = "# T\n\n## Methods\n\n| Method | x |\n|---|---|\n| `windows` | `window` in a later cell |\n\n## Next\n\n| `window` |\n";
    let listed = listed(section(doc, "Methods"));
    assert!(listed.contains("windows"));
    assert!(
        !listed.contains("window"),
        "only the first cell lists, and only its own section"
    );
}
