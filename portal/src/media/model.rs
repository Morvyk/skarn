//! What the media thread knows of Skarn's outputs and windows.
//!
//! The model is plain data. The Wayland side (`wayland.rs`) keeps the protocol objects and turns
//! their events into calls here, keyed by numbers it chooses (an output's registry name, a
//! toplevel handle's protocol id), so that the rules live where tests reach them without a
//! compositor: when an output or a window counts, and how an identity finds its output.
//!
//! Both protocols deliver properties in batches closed by a `done` event (`wl_output.done`,
//! `ext_foreign_toplevel_handle_v1.done`): events update the pending copy, `done` publishes it.
//! An output is listed once it has a name and its first `done`, a window after its first `done`.
//!
//! Output identities (`skarn_portal_manager_v1.output_identity`) come on another object than
//! the outputs, before or after the output they describe, and are paired with it by name: they
//! are kept by name, and the latest one for a name wins.

use std::collections::HashMap;
use std::fmt;

use wayland_client::protocol::wl_output::Transform;

/// The physical identity of a monitor as Skarn reports it: keys for finding the same monitor
/// again after a restart or a reboot, not labels.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OutputIdentity {
    /// The three-letter EDID PNP manufacturer id ("DEL"); empty without a usable EDID.
    pub make: String,
    /// The EDID monitor name, else the EDID product code as four upper-case hex digits.
    pub model: String,
    /// The EDID serial string, else the EDID serial number in decimal, else empty.
    pub serial: String,
}

/// One output as `wl_output` and `zxdg_output_v1` describe it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputInfo {
    /// The `wl_output` name, i.e. the connector ("DP-1"); empty until Skarn sent it.
    pub name: String,
    /// For people ("Dell Inc. DELL U2723QE (DP-1)").
    pub description: String,
    /// The position in the global layout, in logical pixels.
    pub position: (i32, i32),
    /// The size in logical pixels: the mode, transformed and divided by the scale.
    pub logical_size: (i32, i32),
    /// The current mode in physical pixels.
    pub mode: (i32, i32),
    /// The current mode's refresh rate in mHz, 0 when unknown.
    pub refresh_mhz: i32,
    /// The integer scale Skarn advertises for buffers.
    pub scale: i32,
    pub transform: Transform,
}

impl Default for OutputInfo {
    fn default() -> Self {
        OutputInfo {
            name: String::new(),
            description: String::new(),
            position: (0, 0),
            logical_size: (0, 0),
            mode: (0, 0),
            refresh_mhz: 0,
            scale: 1,
            transform: Transform::Normal,
        }
    }
}

/// One window as ext-foreign-toplevel-list describes it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToplevelInfo {
    /// Unique and stable while Skarn runs: how the picker and restore data name the window.
    pub identifier: String,
    pub app_id: String,
    pub title: String,
}

/// A listed output with the identity Skarn sent for its name, if it sent one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Output<'a> {
    pub info: &'a OutputInfo,
    pub identity: Option<&'a OutputIdentity>,
}

/// One object's properties: `pending` follows the events, `current` is what the last `done`
/// published.
#[derive(Debug)]
struct Entry<T> {
    key: u32,
    pending: T,
    current: Option<T>,
}

impl<T: Clone> Entry<T> {
    fn new(key: u32, pending: T) -> Self {
        Entry {
            key,
            pending,
            current: None,
        }
    }

    fn publish(&mut self) {
        self.current = Some(self.pending.clone());
    }
}

/// Skarn's outputs and windows, in the order they appeared.
#[derive(Debug, Default)]
pub struct Model {
    outputs: Vec<Entry<OutputInfo>>,
    /// By output name.
    identities: HashMap<String, OutputIdentity>,
    toplevels: Vec<Entry<ToplevelInfo>>,
}

impl Model {
    /// A new output, by its registry name. It is not listed before its name and first `done`.
    pub fn add_output(&mut self, global: u32) {
        if self.outputs.iter().all(|entry| entry.key != global) {
            self.outputs.push(Entry::new(global, OutputInfo::default()));
        }
    }

    /// Forgets the output `global` and returns what it last published. Its identity goes with
    /// it: Skarn sends a new one when an output of that name appears again, and a stale one
    /// would describe the monitor that was unplugged.
    pub fn remove_output(&mut self, global: u32) -> Option<OutputInfo> {
        let index = self.outputs.iter().position(|entry| entry.key == global)?;
        let entry = self.outputs.remove(index);
        let name = &entry.pending.name;
        if !name.is_empty() && self.outputs.iter().all(|other| other.pending.name != *name) {
            self.identities.remove(name);
        }
        entry.current
    }

    /// The pending properties of output `global`, for its events to update.
    pub fn output_pending(&mut self, global: u32) -> Option<&mut OutputInfo> {
        let entry = self.outputs.iter_mut().find(|entry| entry.key == global)?;
        Some(&mut entry.pending)
    }

    /// Publishes the pending properties of output `global` (`wl_output.done`). Returns them when
    /// this listed the output, for the log.
    pub fn output_done(&mut self, global: u32) -> Option<&OutputInfo> {
        let entry = self.outputs.iter_mut().find(|entry| entry.key == global)?;
        let listed = |current: &Option<OutputInfo>| current.as_ref().is_some_and(|info| !info.name.is_empty());
        let was_listed = listed(&entry.current);
        entry.publish();
        if was_listed {
            None
        } else {
            entry.current.as_ref().filter(|info| !info.name.is_empty())
        }
    }

    /// Records the identity of the output named `name`, which may not exist yet. A later
    /// identity for the same name replaces this one.
    pub fn set_identity(&mut self, name: String, identity: OutputIdentity) {
        self.identities.insert(name, identity);
    }

    /// The listed outputs: named, and published at least once.
    pub fn outputs(&self) -> impl Iterator<Item = Output<'_>> {
        self.outputs
            .iter()
            .filter_map(|entry| entry.current.as_ref())
            .filter(|info| !info.name.is_empty())
            .map(|info| Output {
                info,
                identity: self.identities.get(&info.name),
            })
    }

    /// The listed output named `name`.
    pub fn output(&self, name: &str) -> Option<Output<'_>> {
        self.outputs().find(|output| output.info.name == name)
    }

    /// The registry name of the listed output named `name`, which finds its `wl_output`.
    pub fn output_global(&self, name: &str) -> Option<u32> {
        self.outputs
            .iter()
            .find(|entry| entry.current.as_ref().is_some_and(|info| info.name == name))
            .map(|entry| entry.key)
    }

    /// A new window, by its handle's protocol id. It is not listed before its first `done`.
    pub fn add_toplevel(&mut self, key: u32) {
        // A protocol id is only reused after its handle was destroyed, i.e. removed here.
        self.toplevels.retain(|entry| entry.key != key);
        self.toplevels.push(Entry::new(key, ToplevelInfo::default()));
    }

    /// The pending properties of window `key`, for its events to update.
    pub fn toplevel_pending(&mut self, key: u32) -> Option<&mut ToplevelInfo> {
        let entry = self.toplevels.iter_mut().find(|entry| entry.key == key)?;
        Some(&mut entry.pending)
    }

    /// Publishes the pending properties of window `key` (`done`).
    pub fn toplevel_done(&mut self, key: u32) {
        if let Some(entry) = self.toplevels.iter_mut().find(|entry| entry.key == key) {
            entry.publish();
        }
    }

    /// Forgets window `key` (`closed`) and returns what it last published.
    pub fn remove_toplevel(&mut self, key: u32) -> Option<ToplevelInfo> {
        let index = self.toplevels.iter().position(|entry| entry.key == key)?;
        self.toplevels.remove(index).current
    }

    /// The listed windows.
    pub fn toplevels(&self) -> impl Iterator<Item = &ToplevelInfo> {
        self.toplevels.iter().filter_map(|entry| entry.current.as_ref())
    }

    /// The listed window with `identifier`.
    pub fn toplevel(&self, identifier: &str) -> Option<&ToplevelInfo> {
        self.toplevels().find(|info| info.identifier == identifier)
    }

    /// The key of the listed window with `identifier`, which finds its handle.
    pub fn toplevel_key(&self, identifier: &str) -> Option<u32> {
        self.toplevels
            .iter()
            .find(|entry| entry.current.as_ref().is_some_and(|info| info.identifier == identifier))
            .map(|entry| entry.key)
    }
}

/// The outputs and windows as `debug model` prints them.
impl fmt::Display for Model {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "outputs:")?;
        let mut outputs = self.outputs().peekable();
        if outputs.peek().is_none() {
            writeln!(f, "  (none)")?;
        }
        for Output { info, identity } in outputs {
            writeln!(f, "  {}: {}", info.name, info.description)?;
            let (x, y) = info.position;
            let (width, height) = info.logical_size;
            let (mode_width, mode_height) = info.mode;
            writeln!(
                f,
                "    logical {width}x{height} at {x},{y}; mode {mode_width}x{mode_height} @ {}.{:03} Hz; \
                 scale {}; transform {}",
                info.refresh_mhz / 1000,
                info.refresh_mhz % 1000,
                info.scale,
                transform_name(info.transform),
            )?;
            match identity {
                Some(OutputIdentity { make, model, serial }) => {
                    writeln!(f, "    identity: make {make:?}, model {model:?}, serial {serial:?}")?
                }
                None => writeln!(f, "    identity: none")?,
            }
        }
        writeln!(f, "toplevels:")?;
        let mut toplevels = self.toplevels().peekable();
        if toplevels.peek().is_none() {
            writeln!(f, "  (none)")?;
        }
        for ToplevelInfo {
            identifier,
            app_id,
            title,
        } in toplevels
        {
            writeln!(f, "  {identifier}: app_id {app_id:?}, title {title:?}")?;
        }
        Ok(())
    }
}

/// `wl_output.transform` as xdg-shell and wlr-randr spell it.
fn transform_name(transform: Transform) -> &'static str {
    match transform {
        Transform::Normal => "normal",
        Transform::_90 => "90",
        Transform::_180 => "180",
        Transform::_270 => "270",
        Transform::Flipped => "flipped",
        Transform::Flipped90 => "flipped-90",
        Transform::Flipped180 => "flipped-180",
        Transform::Flipped270 => "flipped-270",
        _ => "unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(make: &str, model: &str, serial: &str) -> OutputIdentity {
        OutputIdentity {
            make: make.into(),
            model: model.into(),
            serial: serial.into(),
        }
    }

    /// Adds output `global` named `name` and publishes it, as a bind does.
    fn plug(model: &mut Model, global: u32, name: &str) {
        model.add_output(global);
        let info = model.output_pending(global).unwrap();
        info.name = name.into();
        info.description = format!("Monitor ({name})");
        info.logical_size = (1920, 1080);
        info.mode = (1920, 1080);
        info.refresh_mhz = 60_000;
        model.output_done(global);
    }

    fn names(model: &Model) -> Vec<&str> {
        model.outputs().map(|output| output.info.name.as_str()).collect()
    }

    fn titles(model: &Model) -> Vec<(&str, &str)> {
        model
            .toplevels()
            .map(|info| (info.identifier.as_str(), info.title.as_str()))
            .collect()
    }

    #[test]
    fn an_identity_after_its_output_pairs_by_name() {
        let mut model = Model::default();
        plug(&mut model, 7, "DP-1");
        plug(&mut model, 9, "HDMI-A-1");
        assert_eq!(model.output("DP-1").unwrap().identity, None);

        model.set_identity("DP-1".into(), identity("DEL", "DELL U2723QE", "7XK2F83"));
        assert_eq!(
            model.output("DP-1").unwrap().identity,
            Some(&identity("DEL", "DELL U2723QE", "7XK2F83"))
        );
        assert_eq!(model.output("HDMI-A-1").unwrap().identity, None);
    }

    #[test]
    fn an_identity_before_its_output_waits_for_it() {
        let mut model = Model::default();
        model.set_identity("DP-1".into(), identity("DEL", "DELL U2723QE", "7XK2F83"));
        assert_eq!(model.outputs().count(), 0);

        // The global is bound, but its name has not arrived yet.
        model.add_output(3);
        assert_eq!(model.output_done(3), None);
        assert_eq!(model.outputs().count(), 0, "an output without a name is not listed");

        model.output_pending(3).unwrap().name = "DP-1".into();
        assert_eq!(model.outputs().count(), 0, "not listed before done");
        assert_eq!(model.output_done(3).map(|info| info.name.as_str()), Some("DP-1"));
        assert_eq!(model.output_done(3), None, "listed once");
        let output = model.output("DP-1").unwrap();
        assert_eq!(output.identity, Some(&identity("DEL", "DELL U2723QE", "7XK2F83")));
        assert_eq!(model.output_global("DP-1"), Some(3));
    }

    #[test]
    fn the_latest_identity_for_a_name_wins() {
        let mut model = Model::default();
        plug(&mut model, 1, "DP-1");
        model.set_identity("DP-1".into(), identity("DEL", "A", "1"));
        model.set_identity("DP-1".into(), identity("GSM", "B", ""));
        assert_eq!(model.output("DP-1").unwrap().identity, Some(&identity("GSM", "B", "")));
    }

    #[test]
    fn hotplug() {
        let mut model = Model::default();
        plug(&mut model, 1, "DP-1");
        model.set_identity("DP-1".into(), identity("DEL", "DELL U2723QE", "7XK2F83"));

        // A second monitor appears, its identity after its output.
        plug(&mut model, 2, "DP-2");
        model.set_identity("DP-2".into(), identity("GSM", "LG ULTRAGEAR", "104NTAB1C123"));
        assert_eq!(names(&model), ["DP-1", "DP-2"]);

        // DP-1 is unplugged: it and its identity go.
        let removed = model.remove_output(1).unwrap();
        assert_eq!(removed.name, "DP-1");
        assert_eq!(names(&model), ["DP-2"]);
        assert_eq!(model.output_global("DP-1"), None);
        assert_eq!(model.remove_output(1), None, "removed twice");

        // Another monitor on the same connector: until its identity arrives it has none, not
        // the unplugged one's.
        plug(&mut model, 5, "DP-1");
        assert_eq!(model.output("DP-1").unwrap().identity, None);
        model.set_identity("DP-1".into(), identity("AUS", "PG32UCDM", ""));
        assert_eq!(
            model.output("DP-1").unwrap().identity,
            Some(&identity("AUS", "PG32UCDM", ""))
        );
        assert_eq!(names(&model), ["DP-2", "DP-1"]);
        assert_eq!(model.output_global("DP-1"), Some(5));

        // An output that never published leaves nothing behind.
        model.add_output(8);
        assert_eq!(model.remove_output(8), None);
        assert_eq!(names(&model), ["DP-2", "DP-1"]);
    }

    #[test]
    fn output_changes_apply_at_done() {
        let mut model = Model::default();
        plug(&mut model, 1, "DP-1");
        let info = model.output_pending(1).unwrap();
        info.mode = (3840, 2160);
        info.scale = 2;
        info.transform = Transform::_90;
        assert_eq!(model.output("DP-1").unwrap().info.mode, (1920, 1080));
        assert_eq!(model.output_done(1), None, "a change does not list the output again");
        let info = model.output("DP-1").unwrap().info;
        assert_eq!(
            (info.mode, info.scale, info.transform),
            ((3840, 2160), 2, Transform::_90)
        );
        // Events for an unknown output are dropped.
        assert!(model.output_pending(99).is_none());
        assert_eq!(model.output_done(99), None);
        assert_eq!(names(&model), ["DP-1"]);
    }

    #[test]
    fn titles_follow_done() {
        let mut model = Model::default();
        model.add_toplevel(20);
        let info = model.toplevel_pending(20).unwrap();
        info.identifier = "aa11".into();
        info.app_id = "org.gnome.Nautilus".into();
        info.title = "Home".into();
        assert_eq!(model.toplevels().count(), 0, "not listed before done");
        model.toplevel_done(20);
        assert_eq!(titles(&model), [("aa11", "Home")]);

        model.toplevel_pending(20).unwrap().title = "Downloads".into();
        assert_eq!(titles(&model), [("aa11", "Home")], "a new title waits for done");
        model.toplevel_done(20);
        assert_eq!(titles(&model), [("aa11", "Downloads")]);
        assert_eq!(model.toplevel("aa11").unwrap().app_id, "org.gnome.Nautilus");
        assert_eq!(model.toplevel_key("aa11"), Some(20));

        model.add_toplevel(21);
        model.toplevel_pending(21).unwrap().identifier = "bb22".into();
        model.toplevel_done(21);
        assert_eq!(titles(&model), [("aa11", "Downloads"), ("bb22", "")]);

        let closed = model.remove_toplevel(20).unwrap();
        assert_eq!(closed.title, "Downloads");
        assert_eq!(titles(&model), [("bb22", "")]);
        assert_eq!(model.toplevel("aa11"), None);
        assert_eq!(model.toplevel_key("aa11"), None);

        // The protocol id is free again and may come back for a new window.
        model.add_toplevel(20);
        assert_eq!(model.toplevel_pending(20), Some(&mut ToplevelInfo::default()));
        assert_eq!(model.remove_toplevel(20), None, "closed before its first done");
    }

    #[test]
    fn debug_model_text() {
        let mut model = Model::default();
        assert_eq!(model.to_string(), "outputs:\n  (none)\ntoplevels:\n  (none)\n");

        plug(&mut model, 1, "DP-1");
        let info = model.output_pending(1).unwrap();
        info.position = (1920, 0);
        info.logical_size = (1280, 720);
        info.mode = (2560, 1440);
        info.refresh_mhz = 143_998;
        info.scale = 2;
        model.output_done(1);
        model.set_identity("DP-1".into(), identity("DEL", "DELL U2723QE", "7XK2F83"));
        plug(&mut model, 2, "HDMI-A-1");
        model.add_toplevel(4);
        let info = model.toplevel_pending(4).unwrap();
        info.identifier = "f3a9".into();
        info.app_id = "org.gnome.Nautilus".into();
        info.title = "Home".into();
        model.toplevel_done(4);

        assert_eq!(
            model.to_string(),
            "outputs:
  DP-1: Monitor (DP-1)
    logical 1280x720 at 1920,0; mode 2560x1440 @ 143.998 Hz; scale 2; transform normal
    identity: make \"DEL\", model \"DELL U2723QE\", serial \"7XK2F83\"
  HDMI-A-1: Monitor (HDMI-A-1)
    logical 1920x1080 at 0,0; mode 1920x1080 @ 60.000 Hz; scale 1; transform normal
    identity: none
toplevels:
  f3a9: app_id \"org.gnome.Nautilus\", title \"Home\"
"
        );
    }
}
