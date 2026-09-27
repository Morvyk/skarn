//! HTTP through `curl` (01 §7.3.7, D-R2): the helper links no HTTP or TLS library (ARC-16), so a
//! request is one `curl` process whose stdout is read up to a cap. The forecast, the place lookups
//! and (HLP.5) album art over `https` go through here.
//!
//! **What may be fetched.** Only `https`, also after a redirect (`--proto`, `--proto-redir`), and
//! checked here before curl starts, so a refused URL never becomes a process. With a fixture URL
//! set (contract §1.7: `SKARN_PANEL_WEATHER_URL` and its siblings, which imply 01's
//! `SKARN_PANEL_TEST_URLS`) `http` and `file` are allowed as well, for the tests' fixture servers
//! and files. With `SKARN_PANEL_OFFLINE=1` nothing leaves the machine: only `file://` is read.
//!
//! **Limits.** At most [`MAX_PARALLEL`] requests at once (across every service), 10 s each
//! (curl's `--max-time`, and a watchdog a little longer in case curl itself hangs), at most the
//! caller's cap of bytes (curl's `--max-filesize` when the server says the length, and the read
//! here when it does not). A request whose future is dropped kills its curl.
//!
//! curl is started with `-q` first, so no `~/.curlrc` can add options, `--globoff`, so brackets and
//! braces in a URL are not curl's patterns, and the URL as the value of `--url`, so it is never
//! read as an option.

use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::Semaphore;

use crate::Seams;

/// Requests running at once, for every service together (01 §7.3.7).
pub const MAX_PARALLEL: usize = 2;

/// curl's own limit for a whole request, redirects included.
pub const MAX_TIME: Duration = Duration::from_secs(10);

/// How long the helper waits for curl before it kills it: [`MAX_TIME`] and a margin for its start
/// and exit.
const WATCHDOG: Duration = Duration::from_secs(12);

/// How much of curl's stderr is kept for the error's detail.
const STDERR_CAP: u64 = 512;

static SLOTS: Semaphore = Semaphore::const_new(MAX_PARALLEL);

/// Why a request gave nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HttpError {
    /// No `curl` on `PATH`.
    NotInstalled,
    /// `SKARN_PANEL_OFFLINE=1` and the URL is not a file.
    Offline,
    /// The URL's scheme is not one this helper fetches (`http://` without a fixture URL, say).
    Refused(String),
    /// The answer is larger than the caller's cap.
    TooLarge,
    /// curl failed: its exit code and the first line it wrote to stderr.
    Failed(String),
}

impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HttpError::NotInstalled => f.write_str("curl is not installed"),
            HttpError::Offline => f.write_str("offline (SKARN_PANEL_OFFLINE=1)"),
            HttpError::Refused(scheme) => write!(f, "{scheme}:// URLs are not fetched"),
            HttpError::TooLarge => f.write_str("the answer is too large"),
            HttpError::Failed(detail) => f.write_str(detail),
        }
    }
}

impl std::error::Error for HttpError {}

/// How this helper fetches: which curl, which schemes, whether offline. Cheap to clone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Http {
    curl: Option<PathBuf>,
    /// A fixture URL is set: `http` and `file` are allowed too.
    test_urls: bool,
    offline: bool,
}

impl Http {
    /// The client the seams ask for, with the `curl` found on `PATH`.
    pub fn new(seams: &Seams) -> Http {
        Http::with_curl(find_curl(std::env::var_os("PATH")), seams)
    }

    /// The client the seams ask for, with `curl` (`None`: not installed).
    pub fn with_curl(curl: Option<PathBuf>, seams: &Seams) -> Http {
        Http {
            curl,
            test_urls: seams.test_urls(),
            offline: seams.offline,
        }
    }

    /// Whether curl was found.
    pub fn installed(&self) -> bool {
        self.curl.is_some()
    }

    /// Whether `SKARN_PANEL_OFFLINE=1` stops `url` (only files are read offline).
    pub fn blocked_offline(&self, url: &str) -> bool {
        self.offline && scheme(url).as_deref() != Some("file")
    }

    /// The body at `url`, at most `cap` bytes.
    pub async fn get(&self, url: &str, cap: usize) -> Result<Vec<u8>, HttpError> {
        self.check(url)?;
        let curl = self.curl.as_deref().ok_or(HttpError::NotInstalled)?;
        // The semaphore is never closed.
        let _slot = SLOTS.acquire().await.expect("the request slots are never closed");
        match tokio::time::timeout(WATCHDOG, self.run(curl, url, cap)).await {
            Ok(result) => result,
            Err(_) => Err(HttpError::Failed(format!("no answer within {}s", WATCHDOG.as_secs()))),
        }
    }

    /// Refuses what may not be fetched, before any process exists.
    fn check(&self, url: &str) -> Result<(), HttpError> {
        let scheme = scheme(url).ok_or_else(|| HttpError::Refused(String::new()))?;
        let allowed = match scheme.as_str() {
            "https" => true,
            "http" | "file" => self.test_urls,
            _ => false,
        };
        if !allowed {
            return Err(HttpError::Refused(scheme));
        }
        if self.blocked_offline(url) {
            return Err(HttpError::Offline);
        }
        Ok(())
    }

    /// The protocols curl may use, for the first request and after redirects.
    fn protocols(&self) -> &'static str {
        if self.test_urls { "=https,http,file" } else { "=https" }
    }

    /// The curl command for `url`: every option before the URL, which is `--url`'s value.
    pub(crate) fn command(&self, curl: &Path, url: &str, cap: usize) -> Command {
        let mut command = Command::new(curl);
        command
            // First, or it is not honoured: no ~/.curlrc.
            .arg("-q")
            .args(["--silent", "--show-error", "--fail", "--location", "--globoff"])
            .args(["--max-redirs", "5"])
            .arg("--max-time")
            .arg(MAX_TIME.as_secs().to_string())
            .arg("--max-filesize")
            .arg(cap.to_string())
            .args(["--proto", self.protocols(), "--proto-redir", self.protocols()])
            .arg("--user-agent")
            .arg(format!("Skarn/{}", crate::VERSION))
            .arg("--url")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command
    }

    async fn run(&self, curl: &Path, url: &str, cap: usize) -> Result<Vec<u8>, HttpError> {
        let mut child = match self.command(curl, url, cap).spawn() {
            Ok(child) => child,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Err(HttpError::NotInstalled),
            Err(err) => return Err(HttpError::Failed(format!("cannot run curl: {err}"))),
        };
        let stdout = child.stdout.take().expect("stdout is piped");
        let stderr = child.stderr.take().expect("stderr is piped");
        // stdout first: curl writes its few lines of stderr only at its end, which the pipe's
        // buffer holds, and a body over the cap is not read to its end (curl, blocked on a full
        // pipe, is killed instead).
        let mut body = Vec::new();
        let read = stdout.take(cap as u64 + 1).read_to_end(&mut body).await;
        if body.len() > cap {
            let _ = child.start_kill();
            return Err(HttpError::TooLarge);
        }
        read.map_err(|err| HttpError::Failed(format!("cannot read curl's output: {err}")))?;
        let mut errors = Vec::new();
        let _ = stderr.take(STDERR_CAP).read_to_end(&mut errors).await;
        let status = child
            .wait()
            .await
            .map_err(|err| HttpError::Failed(format!("cannot wait for curl: {err}")))?;
        if status.success() {
            return Ok(body);
        }
        // 63: `--max-filesize` refused what the server announced.
        if status.code() == Some(63) {
            return Err(HttpError::TooLarge);
        }
        let first = String::from_utf8_lossy(&errors);
        let first = first.lines().next().unwrap_or("").trim();
        Err(HttpError::Failed(match status.code() {
            Some(code) if first.is_empty() => format!("curl exited with {code}"),
            Some(code) => format!("curl exited with {code}: {first}"),
            None => "curl was killed".to_owned(),
        }))
    }
}

/// The URL's scheme, lower case; `None` when it has none.
fn scheme(url: &str) -> Option<String> {
    let (scheme, _) = url.split_once("://")?;
    let valid = scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    valid.then(|| scheme.to_ascii_lowercase())
}

/// The first executable `curl` in `path` (the helper's `PATH`, which Skarn passes on).
pub fn find_curl(path: Option<OsString>) -> Option<PathBuf> {
    std::env::split_paths(&path?)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("curl"))
        .find(|curl| {
            curl.metadata()
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
}

/// `text` for a URL's query: everything but the unreserved characters percent-encoded (RFC 3986).
pub fn encode_query(text: &str) -> String {
    let mut encoded = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

#[cfg(test)]
pub(crate) mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    /// A fixture HTTP server on 127.0.0.1: every request gets `status` and `body`, whatever its
    /// path. Counts the connections it accepted.
    pub(crate) struct FixtureServer {
        pub port: u16,
        pub hits: Arc<AtomicUsize>,
    }

    impl FixtureServer {
        pub(crate) fn start(status: u16, body: Vec<u8>) -> FixtureServer {
            FixtureServer::start_with(move |_| (status, body.clone()))
        }

        /// A server answering each request's path with `answer(path)`.
        pub(crate) fn start_with(answer: impl Fn(&str) -> (u16, Vec<u8>) + Send + 'static) -> FixtureServer {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let hits = Arc::new(AtomicUsize::new(0));
            let counted = hits.clone();
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { return };
                    counted.fetch_add(1, Ordering::SeqCst);
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut request = String::new();
                    if reader.read_line(&mut request).is_err() {
                        continue;
                    }
                    let path = request.split(' ').nth(1).unwrap_or("/").to_owned();
                    let mut line = String::new();
                    while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
                        line.clear();
                    }
                    let (status, body) = answer(&path);
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(&body);
                }
            });
            FixtureServer { port, hits }
        }

        pub(crate) fn url(&self, path: &str) -> String {
            format!("http://127.0.0.1:{}{path}", self.port)
        }

        pub(crate) fn hits(&self) -> usize {
            self.hits.load(Ordering::SeqCst)
        }
    }

    /// Seams with a fixture URL set, which allows `http` and `file`.
    pub(crate) fn test_seams() -> Seams {
        Seams {
            weather_url: Some("file:///nonexistent".into()),
            ..Seams::default()
        }
    }

    /// The system's curl, or `None` with a `SKIP:` line.
    pub(crate) fn curl() -> Option<PathBuf> {
        let curl = find_curl(std::env::var_os("PATH"));
        if curl.is_none() {
            eprintln!("SKIP: curl is not installed");
        }
        curl
    }

    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    #[test]
    fn schemes_are_checked_before_curl_runs() {
        let strict = Http::with_curl(Some("/nonexistent/curl".into()), &Seams::default());
        assert_eq!(strict.check("https://api.open-meteo.com/v1"), Ok(()));
        assert_eq!(strict.check("HTTPS://x.org/"), Ok(()));
        assert_eq!(
            strict.check("http://127.0.0.1/"),
            Err(HttpError::Refused("http".into()))
        );
        assert_eq!(
            strict.check("file:///etc/passwd"),
            Err(HttpError::Refused("file".into()))
        );
        assert_eq!(strict.check("ftp://x.org/"), Err(HttpError::Refused("ftp".into())));
        assert_eq!(strict.check("-o/tmp/x"), Err(HttpError::Refused(String::new())));

        let test = Http::with_curl(None, &test_seams());
        assert_eq!(test.check("http://127.0.0.1/"), Ok(()));
        assert_eq!(test.check("file:///x"), Ok(()));
        assert_eq!(test.check("gopher://x/"), Err(HttpError::Refused("gopher".into())));

        let offline = Http::with_curl(
            None,
            &Seams {
                offline: true,
                ..test_seams()
            },
        );
        assert_eq!(offline.check("https://x.org/"), Err(HttpError::Offline));
        assert_eq!(offline.check("http://127.0.0.1/"), Err(HttpError::Offline));
        assert_eq!(offline.check("file:///x"), Ok(()));
        assert!(!offline.blocked_offline("file:///x"));
    }

    #[test]
    fn without_curl_nothing_is_fetched() {
        let http = Http::with_curl(None, &Seams::default());
        assert!(!http.installed());
        assert_eq!(block_on(http.get("https://x.org/", 10)), Err(HttpError::NotInstalled));
    }

    #[test]
    fn http_is_refused_without_a_fixture_url() {
        let Some(curl) = curl() else { return };
        let server = FixtureServer::start(200, b"secret".to_vec());
        let strict = Http::with_curl(Some(curl.clone()), &Seams::default());
        assert_eq!(
            block_on(strict.get(&server.url("/x"), 100)),
            Err(HttpError::Refused("http".into()))
        );
        // curl's own `--proto` refuses it too, without connecting.
        let output = block_on(async { strict.command(&curl, &server.url("/x"), 100).output().await }).unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert_eq!(server.hits(), 0, "curl connected to a refused URL");

        let test = Http::with_curl(Some(curl), &test_seams());
        assert_eq!(block_on(test.get(&server.url("/x"), 100)), Ok(b"secret".to_vec()));
        assert_eq!(server.hits(), 1);
    }

    #[test]
    fn redirects_stay_on_https_and_the_url_is_never_an_option() {
        let strict = Http::with_curl(None, &Seams::default());
        let args: Vec<_> = strict
            .command(Path::new("curl"), "https://x.org/", 1)
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args[0], "-q", "-q only works first");
        let redir = args.iter().position(|arg| arg == "--proto-redir").unwrap();
        assert_eq!(args[redir + 1], "=https");
        assert_eq!(
            args[args.len() - 2..],
            ["--url".to_owned(), "https://x.org/".to_owned()]
        );
    }

    #[test]
    fn fixture_bodies_files_failures_and_caps() {
        let Some(curl) = curl() else { return };
        let http = Http::with_curl(Some(curl), &test_seams());
        let ok = FixtureServer::start(200, vec![b'a'; 1000]);
        assert_eq!(block_on(http.get(&ok.url("/"), 1000)).unwrap().len(), 1000);
        assert_eq!(block_on(http.get(&ok.url("/"), 999)), Err(HttpError::TooLarge));

        let missing = FixtureServer::start(404, b"no".to_vec());
        match block_on(http.get(&missing.url("/"), 1000)) {
            Err(HttpError::Failed(detail)) => assert!(detail.contains("22"), "{detail}"),
            other => panic!("{other:?}"),
        }

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("body.json");
        std::fs::write(&file, b"{}").unwrap();
        let url = format!("file://{}", file.display());
        assert_eq!(block_on(http.get(&url, 10)), Ok(b"{}".to_vec()));
        assert!(matches!(
            block_on(http.get(&format!("file://{}/none", dir.path().display()), 10)),
            Err(HttpError::Failed(_))
        ));
    }

    #[test]
    fn curl_is_found_on_path() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        assert_eq!(find_curl(Some(bin.clone().into())), None);
        let curl = bin.join("curl");
        std::fs::write(&curl, "#!/bin/sh\n").unwrap();
        assert_eq!(find_curl(Some(bin.clone().into())), None, "not executable");
        std::fs::set_permissions(&curl, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = std::env::join_paths([Path::new("relative"), &bin]).unwrap();
        assert_eq!(find_curl(Some(path)), Some(curl));
        assert_eq!(find_curl(None), None);
    }

    #[test]
    fn queries_are_percent_encoded() {
        assert_eq!(encode_query("São Paulo"), "S%C3%A3o%20Paulo");
        assert_eq!(encode_query("a&b=c#d"), "a%26b%3Dc%23d");
        assert_eq!(encode_query("Umeå-1_~."), "Ume%C3%A5-1_~.");
    }
}
