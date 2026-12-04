//! Monitor identities, configured placeholders and pure layout changes.
use crate::{
    document::{key_path, Document},
    geometry::{self, Placement, Rect},
};

#[derive(Clone, Debug)]
pub struct Monitor {
    pub name: String,
    pub label: String,
    pub mode: String,
    pub rect: Option<Rect>,
    pub scale: f64,
    pub transform: String,
    pub enabled: bool,
    pub connected: bool,
    pub focused: bool,
    pub pointer: bool,
    /// The monitor it shows instead of being a screen of its own (`[outputs] mirror`).
    pub mirror: Option<String>,
}
impl Monitor {
    /// Whether it is a screen of the arrangement: connected, enabled and no mirror.
    pub fn active(&self) -> bool {
        self.connected && self.enabled && self.mirror.is_none() && self.rect.is_some()
    }
}

#[derive(Clone, Debug, Default)]
pub struct Layout {
    initialized: bool,
    pub monitors: Vec<Monitor>,
    pub selected: Option<String>,
    pub fit_revision: u64,
}
impl Layout {
    pub fn configured(doc: &Document) -> Self {
        let mut layout = Self::default();
        layout.reconcile(doc, vec![]);
        layout
    }
    pub fn selected(&self) -> Option<&Monitor> {
        self.monitors
            .iter()
            .find(|m| Some(&m.name) == self.selected.as_ref())
    }
    /// Live objects replace only matching connector identities. Unplugged configured
    /// outputs stay selectable; selection never jumps to a different connector.
    pub fn reconcile(&mut self, doc: &Document, mut live: Vec<Monitor>) {
        if let Some(outputs) = doc
            .value(&key_path(&["outputs"]))
            .and_then(|v| v.as_table_like())
        {
            for (name, _) in outputs.iter().filter(|(name, _)| *name != "*") {
                if live.iter().any(|m| m.name == name) {
                    continue;
                }
                let get = |key: &str| {
                    doc.value(&key_path(&["outputs", name, key]))
                        .or_else(|| doc.value(&key_path(&["outputs", "*", key])))
                };
                let text = |key: &str| get(key).and_then(|v| v.as_str()).unwrap_or("").to_owned();
                let scale = get("scale")
                    .and_then(|v| v.as_float().or_else(|| v.as_integer().map(|v| v as f64)))
                    .unwrap_or(1.0);
                let transform = text("transform");
                let mode = text("mode");
                let position = get("position")
                    .and_then(|v| v.as_array())
                    .and_then(|a| {
                        Some([
                            i32::try_from(a.get(0)?.as_integer()?).ok()?,
                            i32::try_from(a.get(1)?.as_integer()?).ok()?,
                        ])
                    })
                    .unwrap_or([0, 0]);
                let rect = mode
                    .split('@')
                    .next()
                    .and_then(|v| v.split_once('x'))
                    .and_then(|(w, h)| Some([w.parse().ok()?, h.parse().ok()?]))
                    .and_then(|size| geometry::logical_size(size, scale, &transform))
                    .map(|(size, _)| Rect {
                        x: position[0],
                        y: position[1],
                        width: size[0],
                        height: size[1],
                    });
                live.push(Monitor {
                    name: name.into(),
                    label: name.into(),
                    mode,
                    rect,
                    scale,
                    transform,
                    enabled: get("enabled").and_then(|v| v.as_bool()).unwrap_or(true),
                    connected: false,
                    focused: false,
                    pointer: false,
                    mirror: None,
                });
            }
        }
        self.monitors = live;
        if !self.initialized {
            self.selected = self.monitors.first().map(|m| m.name.clone());
            self.initialized = self.selected.is_some();
        }
        if self
            .selected
            .as_ref()
            .is_some_and(|name| !self.monitors.iter().any(|m| &m.name == name))
        {
            self.selected = None;
        }
    }
    pub fn placement(&self, name: &str, wanted: [i32; 2], attraction: f64) -> Option<Placement> {
        let moving = self.monitors.iter().find(|m| m.name == name)?;
        let others: Vec<_> = self
            .monitors
            .iter()
            .filter(|m| m.name != name && m.active())
            .filter_map(|m| m.rect)
            .collect();
        geometry::place(
            moving.rect?,
            wanted,
            if moving.connected { &others } else { &[] },
            attraction,
        )
    }
    pub fn move_to(&mut self, name: &str, position: [i32; 2]) {
        if let Some(rect) = self
            .monitors
            .iter_mut()
            .find(|m| m.name == name)
            .and_then(|m| m.rect.as_mut())
        {
            rect.x = position[0];
            rect.y = position[1];
        }
    }
    pub fn valid(&self) -> bool {
        geometry::legal(
            &self
                .monitors
                .iter()
                .filter(|m| m.active())
                .filter_map(|m| m.rect)
                .collect::<Vec<_>>(),
        )
    }
    /// Explicit Arrange preview: put active monitors in a connected horizontal row.
    pub fn arranged(&self) -> Vec<(String, [i32; 2])> {
        let mut x = 0i64;
        self.monitors
            .iter()
            .filter(|m| m.active())
            .filter_map(|m| {
                let position = [i32::try_from(x).ok()?, 0];
                x += i64::from(m.rect?.width);
                Some((m.name.clone(), position))
            })
            .collect()
    }
}
