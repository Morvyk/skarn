//! Pattern testing uses the compositor's pattern implementation, including its whole-value
//! anchors and compilation limits. Subjects come from a fresh, explicit IPC snapshot.
use skarn_ipc::model::{DecorationMode, Layer, Window};
use skarn_settings::schema;
use std::collections::BTreeMap;
use toml_edit::Item;

// Shared source keeps pattern syntax and resource limits identical. Some parser/report helpers
// are only used by the compositor, while this client uses PatternList::new and is_match.
#[rustfmt::skip]
#[allow(dead_code)]
#[path = "../../src/effects/pattern.rs"]
mod pattern;

pub fn match_keys(table: &str) -> Vec<String> {
    schema::fields()
        .iter()
        .filter(|f| f.path[0] == table && f.path.get(2).is_some_and(|p| p == "exclude"))
        .map(|f| f.path.last().unwrap().clone())
        .collect()
}
#[derive(Clone, Debug)]
pub enum Datum {
    Text(Vec<String>),
    Flag(bool),
}
#[derive(Clone, Debug)]
pub struct Subject {
    pub label: String,
    pub fields: BTreeMap<String, Datum>,
}
#[derive(Debug)]
enum Term {
    Pattern(pattern::PatternList),
    Names(Vec<String>),
    Flag(bool),
}
#[derive(Debug)]
pub struct Matcher {
    terms: BTreeMap<String, Term>,
    exclude: BTreeMap<String, Term>,
}
impl Matcher {
    pub fn new(table: &str, rule: &Item) -> Result<Self, String> {
        let keys = match_keys(table);
        fn terms(item: &Item, keys: &[String]) -> Result<BTreeMap<String, Term>, String> {
            let mut result = BTreeMap::new();
            let Some(table) = item.as_table_like() else {
                return Ok(result);
            };
            for (key, value) in table
                .iter()
                .filter(|(key, _)| keys.iter().any(|name| name == key))
            {
                let term = if let Some(flag) = value.as_bool() {
                    Term::Flag(flag)
                } else {
                    let names: Vec<&str> = if let Some(name) = value.as_str() {
                        vec![name]
                    } else if let Some(array) = value.as_array() {
                        array
                            .iter()
                            .map(|v| {
                                v.as_str()
                                    .ok_or_else(|| format!("{key}: expected a string"))
                            })
                            .collect::<Result<_, _>>()?
                    } else {
                        return Err(format!("{key}: expected a pattern or list"));
                    };
                    if matches!(key, "kind" | "layer") {
                        let allowed: &[&str] = if key == "kind" {
                            schema::PANEL_KINDS
                        } else {
                            &["background", "bottom", "top", "overlay"]
                        };
                        if names.is_empty() || names.iter().any(|name| !allowed.contains(name)) {
                            return Err(format!("{key}: choose at least one supported name"));
                        }
                        Term::Names(names.into_iter().map(str::to_owned).collect())
                    } else {
                        Term::Pattern(
                            pattern::PatternList::new(&names).map_err(|e| format!("{key}: {e}"))?,
                        )
                    }
                };
                result.insert(key.to_owned(), term);
            }
            Ok(result)
        }
        Ok(Self {
            terms: terms(rule, &keys)?,
            exclude: rule
                .get("exclude")
                .map(|item| terms(item, &keys))
                .transpose()?
                .unwrap_or_default(),
        })
    }
    pub fn matches(&self, subject: &Subject) -> bool {
        fn all(terms: &BTreeMap<String, Term>, subject: &Subject) -> bool {
            terms
                .iter()
                .all(|(key, term)| match (term, subject.fields.get(key)) {
                    (Term::Flag(wanted), Some(Datum::Flag(actual))) => wanted == actual,
                    (Term::Pattern(pattern), Some(Datum::Text(values))) => {
                        values.iter().any(|value| pattern.is_match(value))
                    }
                    (Term::Names(wanted), Some(Datum::Text(values))) => wanted.iter().any(|name| {
                        values.iter().any(|value| {
                            if key == "kind" {
                                panel_kind_matches(name, value)
                            } else {
                                name == value
                            }
                        })
                    }),
                    _ => false,
                })
        }
        all(&self.terms, subject) && (self.exclude.is_empty() || !all(&self.exclude, subject))
    }
}
fn panel_kind_matches(name: &str, kind: &str) -> bool {
    name == kind
        || name == "all"
        || match name {
            "popups" => [
                "launcher",
                "calendar",
                "notifications",
                "mixer",
                "network",
                "bluetooth",
                "control_centre",
                "task_preview",
                "task_overflow",
                "clipboard",
                "popup",
            ]
            .contains(&kind),
            "menus" => ["task_menu", "tray_menu"].contains(&kind),
            "covers" => ["wallpaper_picker", "power_grid"].contains(&kind),
            _ => false,
        }
}
impl Subject {
    fn text(&mut self, key: &str, value: impl Into<String>) {
        self.fields
            .insert(key.into(), Datum::Text(vec![value.into()]));
    }
    fn optional(&mut self, key: &str, value: Option<&str>) {
        if let Some(value) = value {
            self.text(key, value);
        }
    }
    pub fn window(window: Window) -> Self {
        let mut subject = Self {
            label: format!("{} · {} — {}", window.id, window.app_id, window.title),
            fields: BTreeMap::new(),
        };
        subject.text("app_id", window.app_id);
        subject.text("title", window.title);
        subject.optional("program", window.program.as_deref());
        subject.optional(
            "sandbox_app_id",
            window.sandbox.as_ref().and_then(|s| s.app_id.as_deref()),
        );
        subject.text(
            "workspace",
            window
                .workspace
                .map(|id| id.to_string())
                .unwrap_or_default(),
        );
        subject.text("output", window.output.unwrap_or_default());
        subject
            .fields
            .insert("tag".into(), Datum::Text(window.tags));
        if let Some(x11) = window.x11 {
            subject.text("x11_class", x11.class);
            subject.text("x11_instance", x11.instance);
            subject.optional("x11_type", x11.window_type.as_deref());
        }
        for (key, value) in [
            ("xwayland", window.xwayland),
            ("focused", window.focused),
            ("fullscreen", window.fullscreen),
            ("maximized", window.maximized),
            ("minimized", window.minimized),
            ("urgent", window.urgent),
            ("floating", window.floating),
            ("modal", window.modal),
            ("dialog", window.transient_for.is_some()),
            (
                "server_decorated",
                window.decorations == DecorationMode::Server,
            ),
        ] {
            subject.fields.insert(key.into(), Datum::Flag(value));
        }
        subject
    }
    pub fn layer(layer: Layer) -> Self {
        let mut subject = Self {
            label: format!("{} · {} ({})", layer.id, layer.namespace, layer.layer),
            fields: BTreeMap::new(),
        };
        subject.text("namespace", layer.namespace);
        subject.text("layer", layer.layer);
        subject.text("output", layer.output.unwrap_or_default());
        subject.optional("program", layer.program.as_deref());
        subject
    }
    pub fn panel(kind: &str, output: &str) -> Self {
        let mut subject = Self {
            label: format!("Potential panel surface: {kind} on {output}"),
            fields: BTreeMap::new(),
        };
        subject.text("kind", kind);
        subject.text("output", output);
        subject
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn matcher(source: &str) -> Matcher {
        Matcher::new(
            "window_rule",
            &source
                .parse::<toml_edit::DocumentMut>()
                .unwrap()
                .into_item(),
        )
        .unwrap()
    }
    #[test]
    fn whole_value_any_of_all_fields_and_exclusion_match_the_compositor_contract() {
        let mut window = Window {
            app_id: "kitty".into(),
            title: "work".into(),
            focused: true,
            ..Default::default()
        };
        let test = matcher("app_id = ['kitty', 'foot']\nfocused = true\nexclude = {title = 'Picture-in-Picture'}\n");
        assert!(test.matches(&Subject::window(window.clone())));
        window.app_id = "kitty-dev".into();
        assert!(!test.matches(&Subject::window(window.clone())));
        window.app_id = "foot".into();
        window.title = "Picture-in-Picture".into();
        assert!(!test.matches(&Subject::window(window.clone())));
        assert!(!matcher("x11_class = '.*'\n").matches(&Subject::window(window.clone())));
        assert!(matcher("exclude = {}\n").matches(&Subject::window(window)));
        assert!(Matcher::new(
            "window_rule",
            &"app_id = 'a)|(b'"
                .parse::<toml_edit::DocumentMut>()
                .unwrap()
                .into_item()
        )
        .is_err());
    }
    #[test]
    fn panel_groups_exclude_the_bar_and_layers_compare_exact_layer_names() {
        assert!(panel_kind_matches("popups", "launcher"));
        assert!(!panel_kind_matches("popups", "bar"));
        let item = "namespace = ['panel', 'rofi']\nlayer = ['top','overlay']\n"
            .parse::<toml_edit::DocumentMut>()
            .unwrap()
            .into_item();
        let matcher = Matcher::new("layer_rule", &item).unwrap();
        assert!(matcher.matches(&Subject::layer(Layer {
            namespace: "rofi".into(),
            layer: "overlay".into(),
            ..Default::default()
        })));
    }
}
