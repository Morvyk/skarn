//! Finding the sources restore data describes among Skarn's outputs and windows as they are now
//! (`MediaCommand::ResolveRestore`): pure functions over the [`Model`], so that the rules are
//! tested without a compositor.
//!
//! Restore data remembers a monitor by the identity Skarn reports from its EDID (make, model,
//! serial) and the connector it was on. It is found again
//!
//! 1. by its serial: the one output of that make, model and serial, wherever it is plugged in
//!    now, so a monitor moved to another port is still found;
//! 2. else on its connector, if the output there has the same make, model and serial: two
//!    monitors whose EDIDs carry the same serial, or none, are told apart by where they are;
//! 3. else, when it had no serial, as the one output of that make and model without a serial:
//!    a monitor without a serial moved to another port.
//!
//! A serial that differs is another unit of the model, never the monitor the user chose; and an
//! output without any identity (no EDID, or no portal manager to report one) is found on its
//! connector only. Identities are read from the model as it is when the data is matched: Skarn
//! sends one for every output that appears, and an output that went takes its identity along.
//!
//! A window is found by its identifier, which Skarn keeps while the window lives and never
//! reuses, so an application restored while Skarn runs gets the same window again; else, as it
//! must be after Skarn restarted, as the one window of its application with the same title, or
//! as the one window of its application. "All monitors" is found while there is a monitor.
//!
//! Each entry is found on its own, and only as a source of a type the application may share now.
//! An entry that finds a source an earlier entry found finds nothing: no source is shared twice.

use super::MediaState;
use super::api::{PersistedSource, PickerTypes, SourceRef, SourceTypes};
use super::model::{Model, OutputIdentity};

/// The longest string restore data keeps, in bytes. A longer window title is kept clipped (see
/// [`clip`]) and compared clipped; anything else that long is no key of this portal's.
pub const MAX_STRING: usize = 512;

/// `string` as restore data keeps it: at most [`MAX_STRING`] bytes, cut at a character boundary.
pub fn clip(string: &str) -> &str {
    if string.len() <= MAX_STRING {
        return string;
    }
    let mut end = MAX_STRING;
    while !string.is_char_boundary(end) {
        end -= 1;
    }
    &string[..end]
}

/// The live source each of `sources` describes, of those `types` allows, or `None` for one that
/// is gone, not allowed, or found already by an earlier entry.
pub fn resolve(model: &Model, sources: &[PersistedSource], types: PickerTypes) -> Vec<Option<SourceRef>> {
    let mut found: Vec<Option<SourceRef>> = Vec::with_capacity(sources.len());
    for source in sources {
        let live = find(model, source, types).filter(|live| !found.iter().flatten().any(|earlier| earlier == live));
        found.push(live);
    }
    found
}

/// The live source `source` describes, if `types` allows its kind.
fn find(model: &Model, source: &PersistedSource, types: PickerTypes) -> Option<SourceRef> {
    match source {
        PersistedSource::Output {
            connector,
            make,
            model: product,
            serial,
        } if types.contains(PickerTypes::MONITOR) => {
            let identity = OutputIdentity {
                make: make.clone(),
                model: product.clone(),
                serial: serial.clone(),
            };
            find_output(model, connector, &identity).map(|name| SourceRef::Output { name })
        }
        PersistedSource::Window {
            app_id,
            title,
            identifier,
        } if types.contains(PickerTypes::WINDOW) => {
            find_window(model, identifier, app_id, title).map(|identifier| SourceRef::Toplevel { identifier })
        }
        PersistedSource::Workspace if types.contains(PickerTypes::WORKSPACE) => {
            model.outputs().next().map(|_| SourceRef::Workspace)
        }
        _ => None,
    }
}

/// The name of the output that is the monitor `identity` names, last seen on `connector`.
fn find_output(model: &Model, connector: &str, identity: &OutputIdentity) -> Option<String> {
    let no_identity = OutputIdentity::default();
    let outputs: Vec<(&str, &OutputIdentity)> = model
        .outputs()
        .map(|output| (output.info.name.as_str(), output.identity.unwrap_or(&no_identity)))
        .collect();
    let unique = |matches: &dyn Fn(&OutputIdentity) -> bool| {
        let mut found = outputs.iter().filter(|(_, live)| matches(live));
        match (found.next(), found.next()) {
            (Some((name, _)), None) => Some((*name).to_owned()),
            _ => None,
        }
    };
    let by_serial = || {
        if identity.serial.is_empty() {
            return None;
        }
        unique(&|live| live == identity)
    };
    let on_connector = || {
        outputs
            .iter()
            .find(|(name, live)| *name == connector && *live == identity)
            .map(|(name, _)| (*name).to_owned())
    };
    // Moved without a serial to tell it by: only when its make and model say what it is.
    let by_model = || {
        let identified = !identity.make.is_empty() || !identity.model.is_empty();
        if !identity.serial.is_empty() || !identified {
            return None;
        }
        unique(&|live| live.make == identity.make && live.model == identity.model && live.serial.is_empty())
    };
    by_serial().or_else(on_connector).or_else(by_model)
}

/// The identifier of the window that is the one with `identifier`, of application `app_id`
/// with `title` when it was remembered.
fn find_window(model: &Model, identifier: &str, app_id: &str, title: &str) -> Option<String> {
    if model.toplevel(identifier).is_some() {
        return Some(identifier.to_owned());
    }
    // Without an application there is nothing but the identifier to go by.
    if app_id.is_empty() {
        return None;
    }
    let windows: Vec<_> = model.toplevels().filter(|window| window.app_id == app_id).collect();
    let titled: Vec<_> = windows
        .iter()
        .copied()
        .filter(|window| clip(&window.title) == title)
        .collect();
    match (&titled[..], &windows[..]) {
        ([window], _) | (_, [window]) => Some(window.identifier.clone()),
        _ => None,
    }
}

impl MediaState {
    /// Finds the live sources restore data describes (`MediaCommand::ResolveRestore`), of those
    /// the application may share: the D-Bus source `types`, where monitors bring "All monitors"
    /// along when Skarn's workspace sources work, as the picker would offer them.
    pub fn resolve_restore(&self, sources: &[PersistedSource], types: SourceTypes) -> Vec<Option<SourceRef>> {
        let types = PickerTypes::for_request(types, self.capabilities().workspace_source);
        resolve(self.model(), sources, types)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EVERYTHING: PickerTypes = PickerTypes::all();

    /// A model with `outputs`, each a connector with an identity (`None`: Skarn sent none), and
    /// `windows`, each an identifier, application and title.
    fn model(outputs: &[(&str, Option<[&str; 3]>)], windows: &[[&str; 3]]) -> Model {
        let mut model = Model::default();
        for (global, (name, identity)) in outputs.iter().enumerate() {
            let global = global as u32 + 1;
            model.add_output(global);
            model.output_pending(global).unwrap().name = (*name).into();
            model.output_done(global);
            if let Some([make, product, serial]) = identity {
                let identity = OutputIdentity {
                    make: (*make).into(),
                    model: (*product).into(),
                    serial: (*serial).into(),
                };
                model.set_identity((*name).into(), identity);
            }
        }
        for (key, [identifier, app_id, title]) in windows.iter().enumerate() {
            let key = key as u32 + 100;
            model.add_toplevel(key);
            let info = model.toplevel_pending(key).unwrap();
            info.identifier = (*identifier).into();
            info.app_id = (*app_id).into();
            info.title = (*title).into();
            model.toplevel_done(key);
        }
        model
    }

    /// A remembered monitor: `[connector, make, model, serial]`.
    fn monitor([connector, make, product, serial]: [&str; 4]) -> PersistedSource {
        PersistedSource::Output {
            connector: connector.into(),
            make: make.into(),
            model: product.into(),
            serial: serial.into(),
        }
    }

    /// A remembered window: `[identifier, app_id, title]`.
    fn window([identifier, app_id, title]: [&str; 3]) -> PersistedSource {
        PersistedSource::Window {
            app_id: app_id.into(),
            title: title.into(),
            identifier: identifier.into(),
        }
    }

    /// What `source` alone finds in `model`.
    fn found(model: &Model, source: &PersistedSource) -> Option<SourceRef> {
        let [found] = <[_; 1]>::try_from(resolve(model, std::slice::from_ref(source), EVERYTHING)).unwrap();
        found
    }

    fn output(name: &str) -> Option<SourceRef> {
        Some(SourceRef::Output { name: name.into() })
    }

    fn toplevel(identifier: &str) -> Option<SourceRef> {
        Some(SourceRef::Toplevel {
            identifier: identifier.into(),
        })
    }

    const DELL: [&str; 3] = ["DEL", "DELL U2723QE", "7XK2F83"];

    #[test]
    fn a_monitor_moved_to_another_port_is_found_by_its_serial() {
        let now = model(&[("HDMI-A-1", None), ("DP-2", Some(DELL))], &[]);
        let dell = monitor(["DP-1", "DEL", "DELL U2723QE", "7XK2F83"]);
        assert_eq!(found(&now, &dell), output("DP-2"));
    }

    #[test]
    fn two_monitors_of_one_model_are_told_apart_by_their_serials() {
        // Plugged in the other way round since the data was issued.
        let now = model(
            &[
                ("DP-1", Some(["GSM", "LG ULTRAGEAR", "B"])),
                ("DP-2", Some(["GSM", "LG ULTRAGEAR", "A"])),
            ],
            &[],
        );
        let a = monitor(["DP-1", "GSM", "LG ULTRAGEAR", "A"]);
        let b = monitor(["DP-2", "GSM", "LG ULTRAGEAR", "B"]);
        assert_eq!(resolve(&now, &[a, b], EVERYTHING), [output("DP-2"), output("DP-1")]);
    }

    #[test]
    fn monitors_without_a_serial_are_told_apart_by_their_connectors() {
        let twins = [Some(["AOC", "2460G5", ""]), Some(["AOC", "2460G5", ""])];
        let now = model(&[("DP-1", twins[0]), ("DP-2", twins[1])], &[]);
        let left = monitor(["DP-1", "AOC", "2460G5", ""]);
        let right = monitor(["DP-2", "AOC", "2460G5", ""]);
        assert_eq!(
            resolve(&now, &[right.clone(), left.clone()], EVERYTHING),
            [output("DP-2"), output("DP-1")]
        );
        // One of them on a connector nobody remembers: which of the two it is, nobody can tell.
        let moved = model(&[("DP-1", twins[0]), ("DP-3", twins[1])], &[]);
        assert_eq!(found(&moved, &right), None);
        assert_eq!(found(&moved, &left), output("DP-1"));
    }

    #[test]
    fn a_monitor_without_a_serial_is_found_on_its_connector_or_as_the_only_one_of_its_model() {
        let aoc = monitor(["DP-1", "AOC", "2460G5", ""]);
        let same_port = model(&[("DP-1", Some(["AOC", "2460G5", ""])), ("DP-2", Some(DELL))], &[]);
        assert_eq!(found(&same_port, &aoc), output("DP-1"));
        let moved = model(&[("HDMI-A-1", Some(["AOC", "2460G5", ""])), ("DP-1", Some(DELL))], &[]);
        assert_eq!(found(&moved, &aoc), output("HDMI-A-1"));
        // A unit of the model with a serial is another monitor, wherever it is.
        let other = model(&[("DP-1", Some(["AOC", "2460G5", "123"]))], &[]);
        assert_eq!(found(&other, &aoc), None);
    }

    #[test]
    fn identical_serials_fall_back_to_the_connector() {
        // Cheap panels carry one serial for every unit.
        let clones = Some(["XYZ", "PANEL", "0000000000001"]);
        let now = model(&[("DP-1", clones), ("DP-2", clones)], &[]);
        let second = monitor(["DP-2", "XYZ", "PANEL", "0000000000001"]);
        assert_eq!(found(&now, &second), output("DP-2"));
        let moved = model(&[("DP-1", clones), ("DP-3", clones)], &[]);
        assert_eq!(found(&moved, &second), None);
    }

    #[test]
    fn a_monitor_replaced_by_another_unit_of_its_model_is_not_found() {
        let replaced = model(&[("DP-1", Some(["DEL", "DELL U2723QE", "9ZZ0000"]))], &[]);
        let dell = monitor(["DP-1", "DEL", "DELL U2723QE", "7XK2F83"]);
        assert_eq!(found(&replaced, &dell), None);
        // Nor another model on its connector, nor a monitor whose identity has not arrived.
        let other = model(&[("DP-1", Some(["GSM", "LG ULTRAGEAR", "7XK2F83"]))], &[]);
        assert_eq!(found(&other, &dell), None);
        let unknown = model(&[("DP-1", None)], &[]);
        assert_eq!(found(&unknown, &dell), None);
    }

    #[test]
    fn a_monitor_without_an_identity_is_found_on_its_connector_only() {
        let bare = monitor(["HDMI-A-1", "", "", ""]);
        let now = model(&[("HDMI-A-1", None), ("DP-1", Some(DELL))], &[]);
        assert_eq!(found(&now, &bare), output("HDMI-A-1"));
        // Any other monitor without one is not it.
        let elsewhere = model(&[("HDMI-A-2", None)], &[]);
        assert_eq!(found(&elsewhere, &bare), None);
        // Nor is an identified monitor on its connector.
        let identified = model(&[("HDMI-A-1", Some(DELL))], &[]);
        assert_eq!(found(&identified, &bare), None);
    }

    #[test]
    fn a_window_is_found_by_its_identifier_then_its_title_then_its_application() {
        let windows = [
            ["aa11", "org.gnome.Nautilus", "Downloads"],
            ["bb22", "org.gnome.Nautilus", "Home"],
            ["cc33", "org.mozilla.firefox", "Mozilla Firefox"],
        ];
        let now = model(&[], &windows);
        // Its identifier, whatever it is called now.
        let nautilus = window(["aa11", "org.gnome.Nautilus", "Pictures"]);
        assert_eq!(found(&now, &nautilus), toplevel("aa11"));
        // After a restart: the one window of the application with its title.
        let home = window(["gone", "org.gnome.Nautilus", "Home"]);
        assert_eq!(found(&now, &home), toplevel("bb22"));
        // The one window of the application, whatever it is called now.
        let firefox = window(["gone", "org.mozilla.firefox", "Old page — Mozilla Firefox"]);
        assert_eq!(found(&now, &firefox), toplevel("cc33"));
    }

    #[test]
    fn two_windows_of_an_application_that_changed_its_title_are_not_told_apart() {
        let now = model(
            &[],
            &[
                ["aa11", "org.gnome.Nautilus", "Downloads"],
                ["bb22", "org.gnome.Nautilus", "Home"],
            ],
        );
        let renamed = window(["gone", "org.gnome.Nautilus", "Pictures"]);
        assert_eq!(found(&now, &renamed), None);
        // Two windows of one title are not told apart either.
        let twins = model(
            &[],
            &[
                ["aa11", "org.gnome.Nautilus", "Home"],
                ["bb22", "org.gnome.Nautilus", "Home"],
            ],
        );
        let home = window(["gone", "org.gnome.Nautilus", "Home"]);
        assert_eq!(found(&twins, &home), None);
        // Without an application there is only the identifier.
        let nameless = model(&[], &[["aa11", "", "Home"]]);
        assert_eq!(found(&nameless, &window(["gone", "", "Home"])), None);
    }

    #[test]
    fn a_long_title_is_compared_as_it_was_kept() {
        let long = format!("{}é tail", "x".repeat(MAX_STRING - 1));
        assert_eq!(clip(&long).len(), MAX_STRING - 1, "cut before the two-byte character");
        assert_eq!(clip("short"), "short");
        let now = model(
            &[],
            &[
                ["aa11", "org.example.Editor", &long],
                ["bb22", "org.example.Editor", "other"],
            ],
        );
        let kept = window(["gone", "org.example.Editor", clip(&long)]);
        assert_eq!(found(&now, &kept), toplevel("aa11"));
    }

    #[test]
    fn all_monitors_are_found_while_there_is_a_monitor() {
        let now = model(&[("DP-1", Some(DELL))], &[]);
        let workspace = PersistedSource::Workspace;
        assert_eq!(found(&now, &workspace), Some(SourceRef::Workspace));
        assert_eq!(found(&model(&[], &[]), &workspace), None);
    }

    #[test]
    fn only_sources_the_application_may_share_are_found() {
        let now = model(&[("DP-1", Some(DELL))], &[["aa11", "org.gnome.Nautilus", "Home"]]);
        let sources = [
            monitor(["DP-1", "DEL", "DELL U2723QE", "7XK2F83"]),
            window(["aa11", "org.gnome.Nautilus", "Home"]),
            PersistedSource::Workspace,
        ];
        assert_eq!(
            resolve(&now, &sources, PickerTypes::WINDOW),
            [None, toplevel("aa11"), None]
        );
        // Monitors, but without working workspace sources.
        assert_eq!(
            resolve(&now, &sources, PickerTypes::MONITOR),
            [output("DP-1"), None, None]
        );
        assert_eq!(
            resolve(&now, &sources, EVERYTHING),
            [output("DP-1"), toplevel("aa11"), Some(SourceRef::Workspace)]
        );
    }

    #[test]
    fn no_source_is_found_twice() {
        let now = model(&[("DP-1", Some(DELL))], &[["aa11", "org.gnome.Nautilus", "Home"]]);
        let dell = monitor(["DP-1", "DEL", "DELL U2723QE", "7XK2F83"]);
        // Both find the one Nautilus window: the second finds nothing.
        let first = window(["gone", "org.gnome.Nautilus", "Home"]);
        let second = window(["gone too", "org.gnome.Nautilus", "Downloads"]);
        assert_eq!(
            resolve(&now, &[dell.clone(), first, dell, second], EVERYTHING),
            [output("DP-1"), toplevel("aa11"), None, None]
        );
        let workspace = PersistedSource::Workspace;
        assert_eq!(
            resolve(&now, &[workspace.clone(), workspace], EVERYTHING),
            [Some(SourceRef::Workspace), None]
        );
    }
}
