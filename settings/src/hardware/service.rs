use skarn_settings::hardware_protocol::{Device, Reply, Request};
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

#[derive(Clone)]
enum Node {
    Backlight { entry: PathBuf, resolved: PathBuf },
    Ddc { bus: u32, identity: String },
}

pub struct Service {
    root: PathBuf,
    ddc: PathBuf,
    timeout: Duration,
    next_token: u64,
    nodes: BTreeMap<String, (Node, Device)>,
}

impl Service {
    pub fn new(root: PathBuf, ddc: PathBuf, timeout: Duration) -> Self {
        Self {
            root,
            ddc,
            timeout,
            next_token: 0,
            nodes: BTreeMap::new(),
        }
    }

    fn command(&self, args: &[&str]) -> Result<String, String> {
        crate::process::output(
            Command::new(&self.ddc).args(args).env("LC_ALL", "C"),
            self.timeout,
        )
    }

    fn add(&mut self, node: Node, mut device: Device) {
        self.next_token += 1;
        device.token = format!("device-{}", self.next_token);
        self.nodes.insert(device.token.clone(), (node, device));
    }

    pub fn handle(&mut self, request: Request) -> Result<Reply, String> {
        if matches!(request, Request::Discover) {
            return Ok(self.discover());
        }
        let (token, percent) = match request {
            Request::Read { token } => (token, None),
            Request::Set { token, percent } => {
                if !percent.is_finite() || !(0.0..=100.0).contains(&percent) {
                    return Err("Hardware brightness must be between 0 and 100%".into());
                }
                (token, Some(percent))
            }
            Request::Discover => unreachable!(),
        };
        let (node, mut device) = self
            .nodes
            .get(&token)
            .cloned()
            .ok_or("Device is no longer available; refresh hardware controls")?;
        let result = self.read_write(&node, &mut device, percent);
        device.error = result.err();
        self.nodes.insert(token, (node, device.clone()));
        Ok(Reply {
            devices: vec![device],
            warning: None,
        })
    }

    fn discover(&mut self) -> Reply {
        self.nodes.clear();
        let mut warnings = Vec::new();
        let backlights = self.root.join("class/backlight");
        match fs::read_dir(&backlights) {
            Ok(entries) => {
                for entry in entries.flatten() {
                    let path = entry.path();
                    let Ok(resolved) = fs::canonicalize(&path) else {
                        continue;
                    };
                    if !resolved.starts_with(
                        fs::canonicalize(&self.root).unwrap_or_else(|_| self.root.clone()),
                    ) {
                        continue;
                    }
                    let connector = self.backlight_connector(&resolved);
                    let node = Node::Backlight {
                        entry: path,
                        resolved,
                    };
                    let mut device = Device {
                        token: String::new(),
                        label: entry.file_name().to_string_lossy().into_owned(),
                        connector,
                        kind: "backlight".into(),
                        current: None,
                        actual: None,
                        maximum: None,
                        error: None,
                    };
                    device.error = self.read_write(&node, &mut device, None).err();
                    self.add(node, device);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => warnings.push(format!("Backlight discovery: {e}")),
        }
        match self.command(&["detect", "--terse"]) {
            Ok(text) => {
                for (bus, identity, connector) in parse_detect(&text) {
                    let node = Node::Ddc { bus, identity: identity.clone() };
                    let mut device = Device { token: String::new(), label: identity, connector: connector.or_else(|| self.ddc_connector(bus)), kind: "ddc".into(), current: None, actual: None, maximum: None, error: None };
                    device.error = self.read_write(&node, &mut device, None).err();
                    self.add(node, device);
                }
            }
            Err(e) => warnings.push(format!("DDC/CI: {e}. Install ddcutil and use your distribution's device access setup if needed.")),
        }
        Reply {
            devices: self.nodes.values().map(|(_, d)| d.clone()).collect(),
            warning: (!warnings.is_empty()).then(|| warnings.join("\n")),
        }
    }

    fn backlight_connector(&self, resolved: &Path) -> Option<String> {
        let device = fs::canonicalize(resolved.join("device")).ok();
        fs::read_dir(self.root.join("class/drm"))
            .ok()?
            .flatten()
            .find_map(|entry| {
                let name = connector_name(&entry.file_name().to_string_lossy());
                if !["eDP-", "LVDS-", "DSI-"]
                    .iter()
                    .any(|prefix| name.starts_with(prefix))
                {
                    return None;
                }
                let connector = fs::canonicalize(entry.path()).ok()?;
                (resolved.starts_with(&connector) || device.as_ref() == Some(&connector))
                    .then_some(name)
            })
    }

    fn ddc_connector(&self, bus: u32) -> Option<String> {
        let bus_path =
            fs::canonicalize(self.root.join(format!("class/i2c-dev/i2c-{bus}/device"))).ok()?;
        fs::read_dir(self.root.join("class/drm"))
            .ok()?
            .flatten()
            .find_map(|entry| {
                (fs::canonicalize(entry.path().join("ddc")).ok().as_ref() == Some(&bus_path))
                    .then(|| connector_name(&entry.file_name().to_string_lossy()))
            })
    }

    fn read_write(
        &self,
        node: &Node,
        device: &mut Device,
        percent: Option<f64>,
    ) -> Result<(), String> {
        match node {
            Node::Backlight { entry, resolved } => {
                if fs::canonicalize(entry).map_err(|e| e.to_string())? != *resolved {
                    return Err("Backlight device changed; refresh controls".into());
                }
                let max = number(&resolved.join("max_brightness"))?;
                if max == 0 {
                    return Err("Backlight reports a zero maximum".into());
                }
                device.maximum = Some(max);
                if let Some(percent) = percent {
                    let value = ((percent / 100.0) * f64::from(max)).round() as u32;
                    let mut file = fs::OpenOptions::new()
                        .write(true)
                        .truncate(true)
                        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
                        .open(resolved.join("brightness"))
                        .map_err(|e| format!("Cannot set backlight: {e}"))?;
                    writeln!(file, "{value}").map_err(|e| e.to_string())?;
                }
                device.current = Some(number(&resolved.join("brightness"))?);
                device.actual = number(&resolved.join("actual_brightness"))
                    .ok()
                    .or(device.current);
            }
            Node::Ddc { bus, identity } => {
                let bus_arg = bus.to_string();
                if percent.is_some() {
                    // Bus numbering can change after unplug/replug. Refuse a stale identity.
                    let now = self.command(&["detect", "--terse", "--bus", &bus_arg])?;
                    if !parse_detect(&now)
                        .iter()
                        .any(|(b, id, _)| b == bus && id == identity)
                    {
                        return Err("Monitor identity changed; refresh hardware controls".into());
                    }
                }
                let read = || {
                    self.command(&["--bus", &bus_arg, "getvcp", "10", "--terse"])
                        .and_then(|text| parse_vcp(&text))
                };
                let (current, maximum) = read()?;
                device.current = Some(current);
                device.actual = Some(current);
                device.maximum = Some(maximum);
                if let Some(percent) = percent {
                    let value = ((percent / 100.0) * f64::from(maximum)).round() as u32;
                    self.command(&["--bus", &bus_arg, "setvcp", "10", &value.to_string()])?;
                    let (current, maximum) = read()?;
                    device.current = Some(current);
                    device.actual = Some(current);
                    device.maximum = Some(maximum);
                }
            }
        }
        Ok(())
    }
}

fn number(path: &Path) -> Result<u32, String> {
    fs::read_to_string(path)
        .map_err(|e| e.to_string())?
        .trim()
        .parse()
        .map_err(|e| format!("{}: {e}", path.display()))
}

fn connector_name(text: &str) -> String {
    text.trim()
        .split_once('-')
        .filter(|(prefix, _)| prefix.starts_with("card"))
        .map_or(text.trim(), |(_, name)| name)
        .to_owned()
}

fn parse_detect(text: &str) -> Vec<(u32, String, Option<String>)> {
    let mut result = Vec::new();
    let mut valid = false;
    let mut bus = None;
    let mut identity = String::new();
    let mut connector = None;
    let finish =
        |result: &mut Vec<_>, valid, bus, identity: &String, connector: &Option<String>| {
            if valid {
                if let Some(bus) = bus {
                    if !identity.is_empty() {
                        result.push((bus, identity.clone(), connector.clone()));
                    }
                }
            }
        };
    for line in text.lines().chain(["Display end"]) {
        let line = line.trim();
        if line.starts_with("Display ") || line.starts_with("Invalid display") {
            finish(&mut result, valid, bus, &identity, &connector);
            valid = line.starts_with("Display ");
            bus = None;
            identity.clear();
            connector = None;
        } else if let Some(value) = line.strip_prefix("I2C bus:") {
            bus = value
                .trim()
                .strip_prefix("/dev/i2c-")
                .and_then(|v| v.parse().ok());
        } else if let Some(value) = line.strip_prefix("Monitor:") {
            identity = value.trim().to_owned();
        } else if let Some(value) = line.strip_prefix("DRM connector:") {
            connector = Some(connector_name(value));
        }
    }
    result
}

fn parse_vcp(text: &str) -> Result<(u32, u32), String> {
    for line in text.lines() {
        let fields: Vec<_> = line.split_whitespace().collect();
        if fields.len() == 5 && fields[..3] == ["VCP", "10", "C"] {
            let current = fields[3].parse::<u32>().map_err(|e| e.to_string())?;
            let max = fields[4].parse::<u32>().map_err(|e| e.to_string())?;
            if max > 0 && current <= max {
                return Ok((current, max));
            }
        }
    }
    Err(format!(
        "Monitor did not return a usable brightness range: {}",
        text.trim()
    ))
}

#[cfg(test)]
mod tests;
