//! Explicit, bounded discovery for font/theme pickers and weather location search. None of
//! these workers run at idle; the caller starts them only when opening a picker or searching.
use std::{collections::BTreeSet, path::PathBuf, process::Command, time::Duration};

#[derive(Clone, Debug, Default)]
pub struct Installed {
    pub fonts: Vec<String>,
    pub icons: Vec<String>,
    pub cursors: Vec<String>,
}
pub fn installed() -> Installed {
    let fonts = crate::process::output(
        Command::new("fc-list").arg("--format=%{family}\\n"),
        Duration::from_secs(5),
    )
    .unwrap_or_default()
    .lines()
    .flat_map(|line| line.split(','))
    .map(str::trim)
    .filter(|s| !s.is_empty())
    .map(str::to_owned)
    .collect::<BTreeSet<_>>()
    .into_iter()
    .collect();
    let mut roots = vec![
        PathBuf::from("/usr/share/icons"),
        PathBuf::from("/usr/local/share/icons"),
    ];
    if let Some(home) = std::env::var_os("HOME") {
        roots.push(PathBuf::from(&home).join(".icons"));
        roots.push(PathBuf::from(home).join(".local/share/icons"));
    }
    if let Some(data) = std::env::var_os("XDG_DATA_HOME") {
        roots.push(PathBuf::from(data).join("icons"));
    }
    if let Some(data) = std::env::var_os("XDG_DATA_DIRS") {
        roots.extend(std::env::split_paths(&data).map(|p| p.join("icons")));
    }
    let (mut icons, mut cursors) = (BTreeSet::new(), BTreeSet::new());
    for root in roots {
        for entry in std::fs::read_dir(root)
            .into_iter()
            .flatten()
            .take(5000)
            .flatten()
        {
            let path = entry.path();
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if path.join("index.theme").is_file() {
                icons.insert(name.clone());
            }
            if path.join("cursors").is_dir() {
                cursors.insert(name);
            }
        }
    }
    Installed {
        fonts,
        icons: icons.into_iter().collect(),
        cursors: cursors.into_iter().collect(),
    }
}

#[derive(Clone, Debug, serde::Deserialize)]
pub struct Place {
    pub name: String,
    pub latitude: f64,
    pub longitude: f64,
    #[serde(default)]
    pub country: String,
    #[serde(default)]
    pub admin1: String,
}
impl std::fmt::Display for Place {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}{}{} ({:.3}, {:.3})",
            self.name,
            if self.admin1.is_empty() {
                String::new()
            } else {
                format!(", {}", self.admin1)
            },
            if self.country.is_empty() {
                String::new()
            } else {
                format!(", {}", self.country)
            },
            self.latitude,
            self.longitude
        )
    }
}
impl PartialEq for Place {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
            && self.latitude == other.latitude
            && self.longitude == other.longitude
    }
}
pub fn parse_places(body: &str) -> Result<Vec<Place>, String> {
    #[derive(serde::Deserialize)]
    struct Response {
        #[serde(default)]
        results: Vec<Place>,
    }
    if body.len() > 64 * 1024 {
        return Err("Place search response was too large".into());
    }
    let response: Response = serde_json::from_str(body).map_err(|e| e.to_string())?;
    Ok(response
        .results
        .into_iter()
        .filter(|p| {
            p.latitude.is_finite()
                && p.longitude.is_finite()
                && (-90.0..=90.0).contains(&p.latitude)
                && (-180.0..=180.0).contains(&p.longitude)
        })
        .take(10)
        .collect())
}
pub fn search_place(query: &str) -> Result<Vec<Place>, String> {
    if query.trim().is_empty() {
        return Err("Enter a city or place name".into());
    }
    // Same Open-Meteo endpoint, query shape and complete-URL test seam as the panel helper.
    let url = if let Ok(url) = std::env::var("SKARN_PANEL_GEOCODE_URL") {
        url
    } else {
        let escaped: String = query
            .trim()
            .bytes()
            .map(|b| {
                if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                    (b as char).to_string()
                } else {
                    format!("%{b:02X}")
                }
            })
            .collect();
        format!(
            "https://geocoding-api.open-meteo.com/v1/search?count=10&format=json&name={escaped}"
        )
    };
    fetch_places(&url)
}

fn fetch_places(url: &str) -> Result<Vec<Place>, String> {
    if !url.starts_with("https://")
        && !url.starts_with("http://127.0.0.1:")
        && !url.starts_with("http://[::1]:")
    {
        return Err("Place search needs HTTPS or a loopback fixture URL".into());
    }
    let body = crate::process::output(
        Command::new("curl").args([
            "--disable",
            "--fail",
            "--silent",
            "--show-error",
            "--max-time",
            "10",
            "--max-filesize",
            "65536",
            "--proto",
            "=http,https",
            "--noproxy",
            "127.0.0.1,::1",
            "--url",
            url,
        ]),
        Duration::from_secs(12),
    )?;
    parse_places(&body)
}

pub fn format_time(format: &str, now: chrono::DateTime<chrono::Local>) -> Result<String, String> {
    use chrono::format::{Item, StrftimeItems};
    let items: Vec<_> = StrftimeItems::new(format).collect();
    if items.iter().any(|item| matches!(item, Item::Error)) {
        return Err("Invalid strftime directive".into());
    }
    Ok(now.format_with_items(items.iter()).to_string())
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn geocoding_uses_a_bounded_loopback_fixture() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let until = std::time::Instant::now() + Duration::from_secs(3);
            let mut socket = loop {
                if let Ok((socket, _)) = listener.accept() {
                    break socket;
                }
                assert!(
                    std::time::Instant::now() < until,
                    "fixture was not contacted"
                );
                std::thread::sleep(Duration::from_millis(10));
            };
            socket
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut request = [0; 2048];
            let n = socket.read(&mut request).unwrap();
            let body = r#"{"results":[{"name":"Göteborg","latitude":57.7,"longitude":11.9,"country":"Sweden"}]}"#;
            write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            String::from_utf8_lossy(&request[..n]).into_owned()
        });
        let result = fetch_places(&format!("http://{address}/fixture?name=G%C3%B6teborg"));
        let request = server.join().unwrap();
        assert!(request.starts_with("GET /fixture?name=G%C3%B6teborg HTTP/1.1"));
        let found = result.unwrap();
        assert_eq!(found[0].name, "Göteborg");
        assert_eq!(found[0].latitude, 57.7);
    }
    #[test]
    fn places_filter_bad_coordinates_and_time_formats_never_panic() {
        let found = parse_places(r#"{"results":[{"name":"Göteborg","latitude":57.7,"longitude":11.9},{"name":"Bad","latitude":91,"longitude":0}]}"#).unwrap();
        assert_eq!(found.len(), 1);
        assert!(format_time("%Y-%m-%d", chrono::Local::now()).is_ok());
        assert!(format_time("%Q", chrono::Local::now()).is_err());
        assert!(format_time("%", chrono::Local::now()).is_err());
    }
}
