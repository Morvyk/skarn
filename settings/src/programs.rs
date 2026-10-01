//! Installed applications for Spawn's Browse button. Desktop entries are data: discovery never
//! executes them. Commands are written as argv arrays, preserving argument boundaries.
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

pub fn scan() -> Vec<(String, String)> {
    let mut roots = Vec::new();
    if let Some(path) = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
    {
        roots.push(path.join("applications"));
    }
    for path in std::env::split_paths(
        &std::env::var_os("XDG_DATA_DIRS").unwrap_or_else(|| "/usr/local/share:/usr/share".into()),
    ) {
        roots.push(path.join("applications"));
    }
    scan_roots(&roots)
}
fn scan_roots(roots: &[PathBuf]) -> Vec<(String, String)> {
    let mut seen = BTreeSet::new();
    let mut result = Vec::new();
    for root in roots {
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        for path in entries.filter_map(Result::ok).map(|e| e.path()).take(5000) {
            if path.extension().is_none_or(|ext| ext != "desktop")
                || !seen.insert(path.file_name().map(|n| n.to_owned()))
            {
                continue;
            }
            if std::fs::metadata(&path).is_ok_and(|m| m.len() <= 65536) {
                if let Ok(source) = std::fs::read_to_string(&path) {
                    if let Some(entry) = desktop(&source, &path) {
                        result.push(entry);
                    }
                }
            }
        }
    }
    result.sort_by_key(|(name, _)| name.to_lowercase());
    result
}
fn desktop(source: &str, path: &Path) -> Option<(String, String)> {
    let mut active = false;
    let mut fields = std::collections::BTreeMap::new();
    for line in source.lines().map(str::trim) {
        if line.starts_with('[') {
            active = line == "[Desktop Entry]";
        } else if active && !line.starts_with('#') {
            if let Some((key, value)) = line.split_once('=') {
                fields.insert(key.trim(), value.trim());
            }
        }
    }
    if fields.get("Type") != Some(&"Application")
        || fields.get("Hidden") == Some(&"true")
        || fields.get("NoDisplay") == Some(&"true")
    {
        return None;
    }
    let name = fields.get("Name")?.to_string();
    let words = words(fields.get("Exec")?)?;
    let mut args = Vec::new();
    for word in words {
        match word.as_str() {
            "%f" | "%F" | "%u" | "%U" => {}
            "%i" => {
                if let Some(icon) = fields.get("Icon") {
                    args.extend(["--icon".into(), icon.to_string()]);
                }
            }
            "%c" => args.push(name.clone()),
            "%k" => args.push(path.to_string_lossy().into_owned()),
            _ => {
                let word = word.replace("%%", "\u{1}");
                if word.contains('%') {
                    return None;
                }
                args.push(word.replace('\u{1}', "%"));
            }
        }
    }
    if args.is_empty() {
        return None;
    }
    let array: toml_edit::Array = args.into_iter().collect();
    Some((name, toml_edit::Value::Array(array).to_string()))
}
fn words(command: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quoted = false;
    let mut escaped = false;
    let mut started = false;
    for ch in command.chars() {
        if escaped {
            word.push(ch);
            escaped = false;
            started = true;
        } else if ch == '\\' {
            escaped = true;
            started = true;
        } else if ch == '"' {
            quoted = !quoted;
            started = true;
        } else if ch.is_whitespace() && !quoted {
            if started {
                words.push(std::mem::take(&mut word));
                started = false;
            }
        } else {
            word.push(ch);
            started = true;
        }
    }
    if quoted || escaped {
        return None;
    }
    if started {
        words.push(word);
    }
    Some(words)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn browse_preserves_argv_and_never_turns_desktop_text_into_shell() {
        let (name, command) = desktop("[Desktop Entry]\nType=Application\nName=Example App\nExec=/usr/bin/example \"two words\" %c %U $(touch-no)\n", Path::new("/fixture.desktop")).unwrap();
        assert_eq!(name, "Example App");
        assert_eq!(
            crate::action_catalog::parse_toml(&command).unwrap(),
            serde_json::json!([
                "/usr/bin/example",
                "two words",
                "Example App",
                "$(touch-no)"
            ])
        );
        assert!(desktop(
            "[Desktop Entry]\nType=Application\nName=Hidden\nHidden=true\nExec=nope\n",
            Path::new("x")
        )
        .is_none());
    }
}
