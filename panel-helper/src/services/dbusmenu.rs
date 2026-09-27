//! The `com.canonical.dbusmenu` client (01 §6.3.2, §7.3.4): a tray item's menu, read from the
//! application and turned into the bounded [`MenuTree`] Skarn draws.
//!
//! A menu is an untrusted tree from another program, so everything here is defensive: the layout
//! is parsed by hand from the reply's values (a malformed node is left out, never a panic), no
//! deeper than [`PARSE_DEPTH`] and no larger than [`PARSE_NODES`] while parsing, and cut to 01
//! §5.7's bounds ([`bounds::MENU_NODES`], [`bounds::MENU_DEPTH`], [`bounds::MENU_LABEL`]) when it
//! becomes a [`MenuTree`], so Skarn never meets a tree it would refuse as a protocol error.
//!
//! What the tray does with a menu (01 §6.3.2): `AboutToShow(0)` with a budget of
//! [`ABOUT_TO_SHOW_PATIENCE`] (an application that never answers still gets its menu shown), then
//! `GetLayout(0, 2)`, which reads the top level and each submenu's entries, so the first level of
//! cascades opens without a round trip; a deeper submenu is read when Skarn says it opened
//! (`GetLayout(node, 1)`) and grafted into the tree ([`Node::graft`]).
//!
//! Labels carry mnemonics as GTK writes them: `_File` is "File" with the access key `F`, `__` a
//! literal underscore ([`mnemonic`]). Shortcuts come as lists of key names and are rendered as
//! Skarn writes chords, `Ctrl+Shift+Q` ([`shortcut`]).

use std::time::Duration;

use skarn_panel_proto::common::bounds;
use skarn_panel_proto::panel::{IconRef, MenuKind, MenuNode, MenuTree, Toggle};
use zbus::proxy::CacheProperties;
use zbus::zvariant::{OwnedValue, Value};

/// The interface.
pub const INTERFACE: &str = "com.canonical.dbusmenu";

/// How long `AboutToShow` may take before the menu is read anyway ([HS §2]: some applications
/// answer slowly or never).
pub const ABOUT_TO_SHOW_PATIENCE: Duration = Duration::from_millis(300);

/// How long `GetLayout` and `Event` may take: within Skarn's 2 s deadline for a menu (01 §5.3),
/// with room for the `AboutToShow` before it.
pub const LAYOUT_PATIENCE: Duration = Duration::from_millis(1500);

/// The depth the first read of a menu asks for: its entries and theirs.
pub const ROOT_DEPTH: i32 = 2;

/// The deepest a layout is parsed, below the node asked for. Deeper nodes are dropped (the bound
/// Skarn accepts is [`bounds::MENU_DEPTH`]; a little more is kept so a graft can still be cut
/// right).
pub const PARSE_DEPTH: usize = bounds::MENU_DEPTH + 2;

/// The most nodes one layout reply is parsed into.
pub const PARSE_NODES: usize = 4 * bounds::MENU_NODES;

/// The largest `icon-data` kept (PNG bytes): an icon's, not a picture's.
pub const ICON_DATA_MAX: usize = 1024 * 1024;

/// One entry of a menu, as the application described it.
#[derive(Clone, Debug, PartialEq)]
pub struct Node {
    pub id: i32,
    /// With its mnemonic: `_Quit`.
    pub label: String,
    pub separator: bool,
    pub enabled: bool,
    pub visible: bool,
    /// `icon-name`: a theme name (or, from careless applications, a path).
    pub icon_name: String,
    /// `icon-data`: PNG bytes, decoded by the tray into [`Node::icon`].
    pub icon_data: Option<Vec<u8>>,
    /// What Skarn draws: filled in by the tray once the icon is resolved.
    pub icon: IconRef,
    pub toggle: Toggle,
    /// Rendered: `Ctrl+Q`.
    pub shortcut: Option<String>,
    /// `children-display = "submenu"`, or entries under it.
    pub submenu: bool,
    pub children: Vec<Node>,
}

impl Default for Node {
    /// dbusmenu's defaults: enabled, visible, no toggle.
    fn default() -> Node {
        Node {
            id: 0,
            label: String::new(),
            separator: false,
            enabled: true,
            visible: true,
            icon_name: String::new(),
            icon_data: None,
            icon: IconRef::None,
            toggle: Toggle::None,
            shortcut: None,
            submenu: false,
            children: Vec::new(),
        }
    }
}

impl Node {
    /// Every node of the tree, this one first, depth first.
    pub fn for_each_mut(&mut self, f: &mut impl FnMut(&mut Node)) {
        f(self);
        for child in &mut self.children {
            child.for_each_mut(f);
        }
    }

    /// Replaces the entries of the node `id` with `children` (a submenu read when it opened).
    /// Whether that node was found.
    pub fn graft(&mut self, id: i32, children: Vec<Node>) -> bool {
        self.graft_inner(id, &mut Some(children))
    }

    fn graft_inner(&mut self, id: i32, children: &mut Option<Vec<Node>>) -> bool {
        if self.id == id {
            let children = children.take().unwrap_or_default();
            self.submenu |= !children.is_empty();
            self.children = children;
            return true;
        }
        self.children.iter_mut().any(|child| child.graft_inner(id, children))
    }

    /// The node `id`, if the tree holds it.
    pub fn find(&self, id: i32) -> Option<&Node> {
        if self.id == id {
            return Some(self);
        }
        self.children.iter().find_map(|child| child.find(id))
    }

    /// The tree Skarn gets, within 01 §5.7's bounds: invisible entries left out, at most
    /// [`bounds::MENU_NODES`] nodes (the root included, the first ones in reading order), no
    /// entries below [`bounds::MENU_DEPTH`] (a submenu there is shown as a plain entry), labels
    /// cut to [`bounds::MENU_LABEL`] bytes.
    pub fn to_tree(&self, revision: u32) -> MenuTree {
        let mut budget = bounds::MENU_NODES;
        let root = self.convert(0, &mut budget).unwrap_or_else(|| empty_root(self.id));
        MenuTree { revision, root }
    }

    fn convert(&self, depth: usize, budget: &mut usize) -> Option<MenuNode> {
        if *budget == 0 {
            return None;
        }
        *budget -= 1;
        let (label, access_key) = mnemonic(&self.label);
        let deepest = depth >= bounds::MENU_DEPTH;
        let mut children = Vec::new();
        if !deepest {
            for child in self.children.iter().filter(|child| child.visible) {
                match child.convert(depth + 1, budget) {
                    Some(node) => children.push(node),
                    None => break,
                }
            }
        }
        let icon = match &self.icon {
            IconRef::Name(name) if name.len() > bounds::STRING => IconRef::None,
            icon => icon.clone(),
        };
        Some(MenuNode {
            id: self.id,
            label: clip(label, bounds::MENU_LABEL),
            access_key,
            kind: if self.separator {
                MenuKind::Separator
            } else {
                MenuKind::Normal
            },
            enabled: self.enabled,
            icon,
            toggle: self.toggle,
            shortcut: self.shortcut.clone().map(|shortcut| clip(shortcut, bounds::STRING)),
            submenu: !deepest && (self.submenu || !children.is_empty()),
            children,
        })
    }
}

fn empty_root(id: i32) -> MenuNode {
    MenuNode {
        id,
        label: String::new(),
        access_key: None,
        kind: MenuKind::Normal,
        enabled: true,
        icon: IconRef::None,
        toggle: Toggle::None,
        shortcut: None,
        submenu: true,
        children: Vec::new(),
    }
}

/// Cuts `text` to at most `max` bytes, on a character boundary.
pub(crate) fn clip(mut text: String, max: usize) -> String {
    if text.len() > max {
        let mut end = max;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    text
}

/// A label without its mnemonic, and the mnemonic: `_File` → ("File", `F`), `Save __as` → ("Save
/// _as", none). Only the first marked character is the access key; a lone `_` at the end is
/// dropped.
pub fn mnemonic(label: &str) -> (String, Option<char>) {
    let mut out = String::with_capacity(label.len());
    let mut key = None;
    let mut chars = label.chars();
    while let Some(c) = chars.next() {
        if c != '_' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('_') => out.push('_'),
            Some(next) => {
                if key.is_none() && !next.is_whitespace() {
                    key = Some(next);
                }
                out.push(next);
            }
            None => {}
        }
    }
    (out, key)
}

/// dbusmenu's `shortcut` (`aas`: chords of key names) as Skarn writes chords: `[["Control", "q"]]`
/// → `Ctrl+Q`; several chords are separated by `, `. `None` when there is none.
pub fn shortcut(chords: &[Vec<String>]) -> Option<String> {
    let rendered: Vec<String> = chords
        .iter()
        .filter(|keys| !keys.is_empty())
        .map(|keys| {
            keys.iter()
                .map(|key| match key.as_str() {
                    "Control" => "Ctrl".to_owned(),
                    "Super" | "Meta" | "Hyper" => "Super".to_owned(),
                    key if key.chars().count() == 1 => key.to_uppercase(),
                    key => key.to_owned(),
                })
                .collect::<Vec<_>>()
                .join("+")
        })
        .collect();
    (!rendered.is_empty()).then(|| rendered.join(", "))
}

// ---------------------------------------------------------------------------------------------
// Parsing
// ---------------------------------------------------------------------------------------------

/// The value inside any number of variants (a child of `av` arrives as a variant holding its
/// structure; some applications wrap property values once more).
fn plain<'a, 'v>(mut value: &'a Value<'v>) -> &'a Value<'v> {
    for _ in 0..4 {
        match value {
            Value::Value(inner) => value = inner,
            _ => break,
        }
    }
    value
}

fn text(value: &Value<'_>) -> Option<String> {
    match plain(value) {
        Value::Str(text) => Some(text.as_str().to_owned()),
        _ => None,
    }
}

fn boolean(value: &Value<'_>) -> Option<bool> {
    match plain(value) {
        Value::Bool(on) => Some(*on),
        _ => None,
    }
}

fn int(value: &Value<'_>) -> Option<i32> {
    match plain(value) {
        Value::I32(n) => Some(*n),
        Value::U32(n) => i32::try_from(*n).ok(),
        Value::I64(n) => i32::try_from(*n).ok(),
        Value::U8(n) => Some(i32::from(*n)),
        Value::I16(n) => Some(i32::from(*n)),
        _ => None,
    }
}

fn bytes(value: &Value<'_>) -> Option<Vec<u8>> {
    let Value::Array(array) = plain(value) else {
        return None;
    };
    if array.len() > ICON_DATA_MAX {
        return None;
    }
    array
        .inner()
        .iter()
        .map(|byte| match byte {
            Value::U8(byte) => Some(*byte),
            _ => None,
        })
        .collect()
}

fn chords(value: &Value<'_>) -> Vec<Vec<String>> {
    let Value::Array(array) = plain(value) else {
        return Vec::new();
    };
    array
        .inner()
        .iter()
        .take(8)
        .filter_map(|chord| match plain(chord) {
            Value::Array(keys) => Some(keys.inner().iter().take(8).filter_map(text).collect()),
            _ => None,
        })
        .collect()
}

/// A node's properties onto `node` (dbusmenu's defaults for the ones not given).
fn apply<'a>(node: &mut Node, properties: impl Iterator<Item = (&'a str, &'a Value<'a>)>) {
    let mut toggle_type = None;
    let mut toggle_state = 0;
    for (name, value) in properties {
        match name {
            "label" => node.label = text(value).unwrap_or_default(),
            "type" => node.separator = text(value).as_deref() == Some("separator"),
            "enabled" => node.enabled = boolean(value).unwrap_or(true),
            "visible" => node.visible = boolean(value).unwrap_or(true),
            "icon-name" => node.icon_name = text(value).unwrap_or_default(),
            "icon-data" => node.icon_data = bytes(value).filter(|data| !data.is_empty()),
            "toggle-type" => toggle_type = text(value),
            "toggle-state" => toggle_state = int(value).unwrap_or(0),
            "children-display" => node.submenu = text(value).as_deref() == Some("submenu"),
            "shortcut" => node.shortcut = shortcut(&chords(value)),
            _ => {}
        }
    }
    // -1 is "indeterminate", drawn unchecked.
    let on = toggle_state == 1;
    node.toggle = match toggle_type.as_deref() {
        Some("checkmark") => Toggle::Check(on),
        Some("radio") => Toggle::Radio(on),
        _ => Toggle::None,
    };
}

fn fresh(id: i32) -> Node {
    Node { id, ..Node::default() }
}

/// One child of a layout (`(ia{sv}av)` in a variant), `depth` below the node asked for; `None`
/// when malformed or over a parse bound.
fn parse_child(value: &Value<'_>, depth: usize, budget: &mut usize) -> Option<Node> {
    if depth > PARSE_DEPTH || *budget == 0 {
        return None;
    }
    let Value::Structure(structure) = plain(value) else {
        return None;
    };
    let [id, properties, children] = structure.fields() else {
        return None;
    };
    let id = int(id)?;
    *budget -= 1;
    let mut node = fresh(id);
    if let Value::Dict(properties) = plain(properties) {
        let named = properties.iter().filter_map(|(name, value)| match plain(name) {
            Value::Str(name) => Some((name.as_str(), value)),
            _ => None,
        });
        apply(&mut node, named);
    }
    if let Value::Array(children) = plain(children) {
        node.children = parse_children(children.inner().iter(), depth + 1, budget);
    }
    node.submenu |= !node.children.is_empty();
    Some(node)
}

fn parse_children<'a>(children: impl Iterator<Item = &'a Value<'a>>, depth: usize, budget: &mut usize) -> Vec<Node> {
    let mut out = Vec::new();
    for child in children {
        if *budget == 0 {
            break;
        }
        if let Some(node) = parse_child(child, depth, budget) {
            out.push(node);
        }
    }
    out
}

/// The body of a `GetLayout` reply.
pub type Layout = (
    u32,
    (i32, std::collections::HashMap<String, OwnedValue>, Vec<OwnedValue>),
);

/// A `GetLayout` reply as a tree rooted at the node asked for, and the layout's revision.
pub fn parse_layout(layout: &Layout) -> (u32, Node) {
    let (revision, (id, properties, children)) = layout;
    let mut budget = PARSE_NODES;
    let mut root = fresh(*id);
    apply(
        &mut root,
        properties.iter().map(|(name, value)| (name.as_str(), &**value)),
    );
    root.children = parse_children(children.iter().map(|child| &**child), 1, &mut budget);
    root.submenu |= !root.children.is_empty();
    (*revision, root)
}

// ---------------------------------------------------------------------------------------------
// Calls
// ---------------------------------------------------------------------------------------------

/// A menu of the application `service` at `path`. Nothing is read or followed until asked.
pub async fn proxy(bus: &zbus::Connection, service: &str, path: &str) -> zbus::Result<zbus::Proxy<'static>> {
    zbus::proxy::Builder::new(bus)
        .destination(service.to_owned())?
        .path(path.to_owned())?
        .interface(INTERFACE)?
        .cache_properties(CacheProperties::No)
        .build()
        .await
}

/// `call` within `patience`, its error as text.
async fn patiently<T>(patience: Duration, call: impl Future<Output = zbus::Result<T>>) -> Result<T, String> {
    match tokio::time::timeout(patience, call).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(err)) => Err(err.to_string()),
        Err(_) => Err(format!("no answer within {patience:?}")),
    }
}

/// `AboutToShow(id)`: lets the application fill the menu in. Its answer does not matter (the
/// layout is read next in any case), nor does its silence past [`ABOUT_TO_SHOW_PATIENCE`].
pub async fn about_to_show(menu: &zbus::Proxy<'_>, id: i32) {
    if let Err(err) = patiently(ABOUT_TO_SHOW_PATIENCE, menu.call::<_, _, bool>("AboutToShow", &(id,))).await {
        tracing::debug!("AboutToShow({id}) on {}: {err}", menu.destination());
    }
}

/// `GetLayout(parent, depth, [])`: every property of the entries `depth` levels below `parent`
/// (-1 for all).
pub async fn layout(menu: &zbus::Proxy<'_>, parent: i32, depth: i32) -> Result<(u32, Node), String> {
    let names: Vec<String> = Vec::new();
    let layout: Layout = patiently(LAYOUT_PATIENCE, menu.call("GetLayout", &(parent, depth, names))).await?;
    Ok(parse_layout(&layout))
}

/// `Event(id, event, "", timestamp)`: `clicked`, `hovered`, `opened` or `closed`.
pub async fn event(menu: &zbus::Proxy<'_>, id: i32, event: &str) -> Result<(), String> {
    // dbusmenu's timestamp is the event's time in seconds, as KDE sends it; applications do not
    // compare it with anything of Skarn's.
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_secs() as u32)
        .unwrap_or(0);
    let data = Value::from("");
    patiently(
        LAYOUT_PATIENCE,
        menu.call::<_, _, ()>("Event", &(id, event, data, timestamp)),
    )
    .await
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use zbus::zvariant::{Array, Dict, Signature, StructureBuilder};

    use super::*;

    #[test]
    fn mnemonics_are_resolved() {
        assert_eq!(mnemonic("_File"), ("File".into(), Some('F')));
        assert_eq!(mnemonic("Save __as"), ("Save _as".into(), None));
        assert_eq!(mnemonic("E_xit _now"), ("Exit now".into(), Some('x')));
        assert_eq!(mnemonic("trailing_"), ("trailing".into(), None));
        assert_eq!(mnemonic("_ space"), (" space".into(), None));
        assert_eq!(mnemonic("plain"), ("plain".into(), None));
        assert_eq!(mnemonic("_Ärger"), ("Ärger".into(), Some('Ä')));
    }

    #[test]
    fn shortcuts_are_written_as_chords() {
        let chord = |keys: &[&str]| keys.iter().map(|key| key.to_string()).collect::<Vec<_>>();
        assert_eq!(shortcut(&[chord(&["Control", "q"])]).as_deref(), Some("Ctrl+Q"));
        assert_eq!(
            shortcut(&[chord(&["Control", "Shift", "Delete"]), chord(&["Super", "x"])]).as_deref(),
            Some("Ctrl+Shift+Delete, Super+X")
        );
        assert_eq!(shortcut(&[]), None);
        assert_eq!(shortcut(&[Vec::new()]), None);
    }

    /// A child as dbusmenu nests it: a variant holding `(ia{sv}av)`.
    fn child(id: i32, properties: &[(&str, Value<'static>)], children: Vec<Value<'static>>) -> Value<'static> {
        let mut dict = Dict::new(&Signature::Str, &Signature::Variant);
        for (name, value) in properties {
            dict.append(
                Value::from(name.to_string()),
                Value::Value(Box::new(value.try_clone().unwrap())),
            )
            .unwrap();
        }
        let mut array = Array::new(&Signature::Variant);
        for child in children {
            array.append(Value::Value(Box::new(child))).unwrap();
        }
        let structure = StructureBuilder::new()
            .append_field(Value::I32(id))
            .append_field(Value::Dict(dict))
            .append_field(Value::Array(array))
            .build()
            .unwrap();
        Value::Value(Box::new(Value::Structure(structure)))
    }

    fn layout(children: Vec<Value<'static>>) -> Layout {
        let children = children
            .into_iter()
            .map(|child| OwnedValue::try_from(child).unwrap())
            .collect();
        (7, (0, HashMap::new(), children))
    }

    #[test]
    fn a_layout_becomes_a_tree_with_every_kind_of_entry() {
        let shortcut = {
            let mut keys = Array::new(&Signature::Str);
            keys.append(Value::from("Control")).unwrap();
            keys.append(Value::from("q")).unwrap();
            let mut chords = Array::new(&Signature::static_array(&Signature::Str));
            chords.append(Value::Array(keys)).unwrap();
            Value::Array(chords)
        };
        let layout = layout(vec![
            child(1, &[("label", Value::from("_Open"))], vec![]),
            child(2, &[("type", Value::from("separator"))], vec![]),
            child(
                3,
                &[
                    ("label", Value::from("More")),
                    ("children-display", Value::from("submenu")),
                ],
                vec![
                    child(
                        4,
                        &[
                            ("label", Value::from("Check")),
                            ("toggle-type", Value::from("checkmark")),
                            ("toggle-state", Value::I32(1)),
                        ],
                        vec![],
                    ),
                    child(
                        5,
                        &[
                            ("label", Value::from("Radio")),
                            ("toggle-type", Value::from("radio")),
                            ("toggle-state", Value::I32(0)),
                            ("enabled", Value::Bool(false)),
                        ],
                        vec![],
                    ),
                ],
            ),
            child(
                6,
                &[("label", Value::from("Hidden")), ("visible", Value::Bool(false))],
                vec![],
            ),
            child(
                7,
                &[
                    ("label", Value::from("_Quit")),
                    ("icon-name", Value::from("application-exit")),
                    ("shortcut", shortcut),
                ],
                vec![],
            ),
            // Malformed: dropped, the rest kept.
            Value::from("not a node"),
        ]);
        let (revision, root) = parse_layout(&layout);
        assert_eq!(revision, 7);
        let tree = root.to_tree(revision);
        let entries = &tree.root.children;
        assert_eq!(
            entries.iter().map(|node| node.id).collect::<Vec<_>>(),
            [1, 2, 3, 7],
            "the invisible entry is left out"
        );
        assert_eq!((entries[0].label.as_str(), entries[0].access_key), ("Open", Some('O')));
        assert_eq!(entries[1].kind, MenuKind::Separator);
        assert!(entries[2].submenu);
        assert_eq!(entries[2].children[0].toggle, Toggle::Check(true));
        assert_eq!(entries[2].children[1].toggle, Toggle::Radio(false));
        assert!(!entries[2].children[1].enabled);
        assert_eq!(entries[3].label, "Quit");
        assert_eq!(entries[3].shortcut.as_deref(), Some("Ctrl+Q"));
        assert!(tree.validate_ok());
    }

    trait ValidateOk {
        fn validate_ok(&self) -> bool;
    }

    impl ValidateOk for MenuTree {
        fn validate_ok(&self) -> bool {
            use skarn_panel_proto::Validate;
            self.validate().is_ok()
        }
    }

    #[test]
    fn a_submenu_read_later_is_grafted() {
        let (_, mut root) = parse_layout(&layout(vec![child(
            3,
            &[
                ("label", Value::from("More")),
                ("children-display", Value::from("submenu")),
            ],
            vec![],
        )]));
        assert!(root.find(3).unwrap().children.is_empty());
        let (_, sub) = parse_layout(&(
            8,
            (
                3,
                HashMap::new(),
                vec![OwnedValue::try_from(child(9, &[("label", Value::from("Deep"))], vec![])).unwrap()],
            ),
        ));
        assert!(root.graft(3, sub.children));
        assert_eq!(root.find(9).unwrap().label, "Deep");
        assert!(!root.graft(42, Vec::new()));
    }

    #[test]
    fn huge_and_deep_menus_are_cut_to_the_bounds() {
        // 1500 entries: the tree keeps the first ones, 1000 nodes with its root.
        let mut root = fresh(0);
        root.children = (1..=1500)
            .map(|id| Node {
                label: "x".repeat(400),
                ..fresh(id)
            })
            .collect();
        let tree = root.to_tree(1);
        assert_eq!(tree.root.children.len(), bounds::MENU_NODES - 1);
        assert_eq!(tree.root.children[0].label.len(), bounds::MENU_LABEL);
        assert!(tree.validate_ok());

        // Twenty levels: cut at the bound, the last level no longer a submenu.
        let mut deep = fresh(20);
        for id in (0..20).rev() {
            let mut parent = fresh(id);
            parent.children = vec![deep];
            parent.submenu = true;
            deep = parent;
        }
        let tree = deep.to_tree(1);
        let mut node = &tree.root;
        let mut depth = 0;
        while let Some(child) = node.children.first() {
            node = child;
            depth += 1;
        }
        assert_eq!(depth, bounds::MENU_DEPTH);
        assert!(!node.submenu);
        assert!(tree.validate_ok());
    }

    #[test]
    fn parsing_stops_at_its_depth() {
        let mut value = child(99, &[], vec![]);
        for id in (1..40).rev() {
            value = child(id, &[], vec![value]);
        }
        let (_, root) = parse_layout(&layout(vec![value]));
        let mut depth = 0;
        let mut node = &root;
        while let Some(child) = node.children.first() {
            node = child;
            depth += 1;
        }
        assert!(depth <= PARSE_DEPTH, "{depth}");
    }
}
