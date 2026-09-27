//! `[workspaces]`: how workspaces behave, and rules for particular workspaces.
//!
//! The table is [`crate::config::Config::workspaces`]. Rules are keyed by `"N"` (a numbered
//! workspace, 1…9999) or `"special:NAME"`; a rule names a numbered workspace, gives a workspace a
//! home output and can keep it in existence while it is empty (`persistent`). Everything that
//! can be wrong with a rule is a config error with the file position of what is wrong, like an
//! unknown key: a key that is neither form, a name on a special workspace, a name the rename
//! action would refuse ([`super::model::validate_name`]) and a name two rules share.

use std::{collections::BTreeMap, fmt, str::FromStr};

use serde::{de, Deserialize, Deserializer, Serialize, Serializer};

use super::model::{validate_name, validate_special_name, Behaviour, MAX_NUMBER};

/// What `focus-workspace` does with a workspace another output shows (01 W5).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum OtherOutput {
    /// Bring it to the focused output; the other output shows what the focused one showed.
    #[default]
    Swap,
    /// Bring it to the focused output; the other output falls back to its previous workspace,
    /// a hidden one, or a new empty one.
    Pull,
    /// Move the focus to the other output instead; nothing moves.
    Jump,
}

impl OtherOutput {
    /// The config spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            OtherOutput::Swap => "swap",
            OtherOutput::Pull => "pull",
            OtherOutput::Jump => "jump",
        }
    }
}

/// `[workspaces]`.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct WorkspacesConfig {
    /// `"swap"` (default), `"pull"` or `"jump"`.
    pub on_other_output: OtherOutput,
    /// Focusing the workspace already shown goes back to the one shown before it.
    pub back_and_forth: bool,
    /// `"+1"`/`"-1"` wrap around at the ends.
    pub wrap: bool,
    /// Switching an output's workspace hides the special workspace shown over it.
    pub hide_special_on_switch: bool,
    /// Windows of hidden workspaces are told they are suspended while nothing captures them.
    pub suspend_hidden: bool,
    /// The output the pointer crosses onto becomes the focused output.
    pub focus_follows_pointer: bool,
    /// Keyed by `"N"` or `"special:NAME"`.
    pub rules: WorkspaceRules,
}

impl Default for WorkspacesConfig {
    fn default() -> Self {
        WorkspacesConfig {
            on_other_output: OtherOutput::Swap,
            back_and_forth: false,
            wrap: true,
            hide_special_on_switch: true,
            suspend_hidden: true,
            focus_follows_pointer: true,
            rules: WorkspaceRules::default(),
        }
    }
}

impl WorkspacesConfig {
    /// The table without its rules, as the model keeps it.
    pub fn behaviour(&self) -> Behaviour {
        Behaviour {
            on_other_output: self.on_other_output,
            back_and_forth: self.back_and_forth,
            wrap: self.wrap,
            hide_special_on_switch: self.hide_special_on_switch,
            suspend_hidden: self.suspend_hidden,
            focus_follows_pointer: self.focus_follows_pointer,
        }
    }

    /// The rules, in key order (numbered workspaces by number, then special ones by name).
    pub fn rules(&self) -> Vec<(WorkspaceKey, WorkspaceRule)> {
        self.rules
            .0
            .iter()
            .map(|(key, rule)| (key.clone(), rule.clone()))
            .collect()
    }

    /// One line for `skarn --check-config`.
    pub fn describe(&self) -> String {
        let rules: Vec<String> = self
            .rules
            .0
            .iter()
            .map(|(key, rule)| {
                let mut parts = vec![key.to_string()];
                if let Some(name) = &rule.name {
                    parts.push(format!("name={name:?}"));
                }
                if let Some(output) = &rule.output {
                    parts.push(format!("output={output}"));
                }
                if rule.persistent {
                    parts.push("persistent".into());
                }
                parts.join(" ")
            })
            .collect();
        format!(
            "on_other_output={} back_and_forth={} wrap={} hide_special_on_switch={} suspend_hidden={} \
             focus_follows_pointer={} rules=[{}]",
            self.on_other_output.as_str(),
            self.back_and_forth,
            self.wrap,
            self.hide_special_on_switch,
            self.suspend_hidden,
            self.focus_follows_pointer,
            rules.join(", ")
        )
    }
}

/// `[workspaces.rules]`: validated as a whole, because two rules must not give the same name.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WorkspaceRules(pub BTreeMap<WorkspaceKey, WorkspaceRule>);

impl Serialize for WorkspaceRules {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for WorkspaceRules {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let rules = BTreeMap::<WorkspaceKey, WorkspaceRule>::deserialize(deserializer)?;
        let mut names: BTreeMap<&str, &WorkspaceKey> = BTreeMap::new();
        for (key, rule) in &rules {
            let Some(name) = &rule.name else { continue };
            if let WorkspaceKey::Special(_) = key {
                return Err(de::Error::custom(format!(
                    "rule \"{key}\": special workspaces have no `name` (their name is in the key)"
                )));
            }
            if let Some(other) = names.insert(name, key) {
                return Err(de::Error::custom(format!(
                    "rules \"{other}\" and \"{key}\" both name their workspace {name:?}"
                )));
            }
        }
        Ok(WorkspaceRules(rules))
    }
}

/// Which workspace a rule is for: `"3"` or `"special:magic"`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WorkspaceKey {
    Regular(u32),
    Special(String),
}

impl fmt::Display for WorkspaceKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WorkspaceKey::Regular(number) => write!(f, "{number}"),
            WorkspaceKey::Special(name) => write!(f, "special:{name}"),
        }
    }
}

impl FromStr for WorkspaceKey {
    type Err = String;
    fn from_str(s: &str) -> Result<WorkspaceKey, String> {
        if let Some(name) = s.strip_prefix("special:") {
            validate_special_name(name).map_err(|reason| format!("workspace rule \"{s}\": {reason}"))?;
            return Ok(WorkspaceKey::Special(name.to_owned()));
        }
        match s.parse::<u32>() {
            Ok(number) if (1..=MAX_NUMBER).contains(&number) && s.bytes().all(|b| b.is_ascii_digit()) => {
                Ok(WorkspaceKey::Regular(number))
            }
            _ => Err(format!(
                "workspace rule \"{s}\": the key must be a workspace number (1…{MAX_NUMBER}) or \"special:NAME\""
            )),
        }
    }
}

/// As written: `"3"` or `"special:magic"`.
impl Serialize for WorkspaceKey {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for WorkspaceKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let key = String::deserialize(deserializer)?;
        key.parse().map_err(de::Error::custom)
    }
}

/// One rule of `[workspaces.rules]`. An unset `name` or `output` is left out when serialised, as
/// in the file: the checks that read them take a string, never `null`.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct WorkspaceRule {
    /// The name of a numbered workspace (valid as for `rename-workspace`); a runtime rename
    /// gives way to it on reload.
    #[serde(deserialize_with = "workspace_name", skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The workspace's home output (a connector name): it is created there, and goes back there
    /// when that output is connected again.
    #[serde(deserialize_with = "output_name", skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    /// The workspace exists even while it is empty and hidden.
    pub persistent: bool,
}

fn workspace_name<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    let name = String::deserialize(deserializer)?;
    validate_name(&name).map_err(|reason| de::Error::custom(format!("workspace name {name:?}: {reason}")))?;
    Ok(Some(name))
}

fn output_name<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    let name = String::deserialize(deserializer)?;
    if name.is_empty() {
        return Err(de::Error::custom("an output name must not be empty"));
    }
    Ok(Some(name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::parse;

    #[test]
    fn defaults_swap_wrap_and_hide_the_special_workspace() {
        let default = WorkspacesConfig::default();
        assert_eq!(parse("").unwrap().workspaces, default);
        assert_eq!(parse("[workspaces]\n").unwrap().workspaces, default);
        assert_eq!(default.on_other_output, OtherOutput::Swap);
        assert!(!default.back_and_forth);
        assert!(default.wrap && default.hide_special_on_switch && default.suspend_hidden);
        assert!(default.focus_follows_pointer);
        assert!(default.rules().is_empty());
    }

    #[test]
    fn behaviour_and_rules_parse() {
        let config = parse(
            "[workspaces]\non_other_output = \"pull\"\nback_and_forth = true\nwrap = false\n\
             [workspaces.rules]\n\"1\" = { name = \"web\", output = \"DP-1\", persistent = true }\n\
             \"special:magic\" = { output = \"HDMI-A-1\" }\n",
        )
        .unwrap()
        .workspaces;
        assert_eq!(config.on_other_output, OtherOutput::Pull);
        let behaviour = config.behaviour();
        assert!(behaviour.back_and_forth && !behaviour.wrap && behaviour.hide_special_on_switch);
        assert_eq!(
            config.rules(),
            vec![
                (
                    WorkspaceKey::Regular(1),
                    WorkspaceRule {
                        name: Some("web".into()),
                        output: Some("DP-1".into()),
                        persistent: true,
                    }
                ),
                (
                    WorkspaceKey::Special("magic".into()),
                    WorkspaceRule {
                        name: None,
                        output: Some("HDMI-A-1".into()),
                        persistent: false,
                    }
                ),
            ]
        );
        assert_eq!(
            config.describe(),
            "on_other_output=pull back_and_forth=true wrap=false hide_special_on_switch=true \
             suspend_hidden=true focus_follows_pointer=true rules=[1 name=\"web\" output=DP-1 persistent, \
             special:magic output=HDMI-A-1]"
        );
        for mode in ["swap", "pull", "jump"] {
            let text = format!("[workspaces]\non_other_output = \"{mode}\"\n");
            assert_eq!(parse(&text).unwrap().workspaces.on_other_output.as_str(), mode);
        }
    }

    /// The line a config error points at.
    fn error_line(text: &str) -> String {
        let err = parse(text).unwrap_err();
        let line = err.split(',').next().unwrap().to_owned();
        assert!(line.starts_with("line "), "no position in {err:?}");
        line
    }

    #[test]
    fn bad_rules_are_errors_with_positions() {
        // Keys that are neither a number in range nor special:NAME.
        for key in ["0", "10000", "+1", "web", "name:web", "special:", "special", "01x", ""] {
            let text = format!("[workspaces]\nwrap = true\n[workspaces.rules]\n\"{key}\" = {{}}\n");
            assert_eq!(error_line(&text), "line 4", "key {key:?}");
        }
        // A name on a special workspace, and invalid names.
        assert!(parse("[workspaces.rules]\n\"special:a\" = { name = \"x\" }\n")
            .unwrap_err()
            .starts_with("line "));
        for name in ["", "12", "+x", "-x", "a:b", "previous", "empty", "special", "tab\there"] {
            let text = format!("[workspaces.rules]\n\"1\" = {{}}\n\"2\" = {{ name = {name:?} }}\n");
            assert_eq!(error_line(&text), "line 3", "name {name:?}");
        }
        let long = "x".repeat(65);
        assert!(parse(&format!("[workspaces.rules]\n\"2\" = {{ name = \"{long}\" }}\n")).is_err());
        // Two rules with one name.
        let err = parse("[workspaces.rules]\n\"1\" = { name = \"web\" }\n\"2\" = { name = \"web\" }\n").unwrap_err();
        assert!(err.starts_with("line ") && err.contains("\"web\""), "{err}");
        // Unknown keys, in the table and in a rule; bad values.
        assert_eq!(error_line("[workspaces]\nwarp = true\n"), "line 2");
        assert_eq!(error_line("[workspaces.rules]\n\"1\" = { persist = true }\n"), "line 2");
        assert_eq!(error_line("[workspaces]\non_other_output = \"steal\"\n"), "line 2");
        assert_eq!(error_line("[workspaces.rules]\n\"1\" = { output = \"\" }\n"), "line 2");
    }

    #[test]
    fn the_example_parses_with_and_without_its_rules() {
        let example = include_str!("../../config.example.toml");
        assert_eq!(parse(example).unwrap().workspaces, WorkspacesConfig::default());
        // The commented rules, switched on.
        let start = example.find("# [workspaces.rules]").unwrap();
        let rules: String = example[start..]
            .lines()
            .take_while(|line| line.starts_with("# [") || line.starts_with("# \""))
            .map(|line| format!("{}\n", &line[2..]))
            .collect();
        let with_rules = format!("{}{rules}", &example[..start]);
        let config = parse(&with_rules).unwrap().workspaces;
        let keys: Vec<String> = config.rules().iter().map(|(key, _)| key.to_string()).collect();
        assert_eq!(keys, ["1", "2", "special:magic"]);
    }

    #[test]
    fn keys_display_as_written() {
        for key in ["1", "9999", "special:magic", "special:a b"] {
            assert_eq!(key.parse::<WorkspaceKey>().unwrap().to_string(), key);
        }
    }
}
