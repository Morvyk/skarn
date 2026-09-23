//! The wire format of `skarn_file_chooser::ipc`, pinned to the examples of the contract
//! (`docs/design/portal/00-contract.md` §4.5), and the binary's side of the process contract
//! (§4.1) as far as it holds without a display: `--check`, the exit statuses, and exactly one
//! line on stdout whatever happens.
//!
//! The portal's own tests use fake choosers that print these very lines, so a change here that
//! breaks a golden line breaks the two sides apart.

use skarn_file_chooser::ipc::{FsPath, Request, RequestKind, Response, Results};

/// The requests of §4.5, byte for byte.
const REQUESTS: [&str; 3] = [
    r#"{"version":1,"kind":"open_file","handle":"/org/freedesktop/portal/desktop/request/1_73/gtk3829","app_id":"","parent_window":"wayland:Rj9sWb5cQ2zhH3X1k0aB8dLmNpQrStUv","title":"Open Images","options":{"accept_label":"_Open","modal":true,"multiple":true,"filters":[["Images",[[0,"*.png"],[0,"*.[jJ][pP][gG]"],[1,"image/*"]]],["All files",[[0,"*"]]]],"current_filter":["Images",[[0,"*.png"],[0,"*.[jJ][pP][gG]"],[1,"image/*"]]],"choices":[["encoding","Encoding",[["utf8","Unicode (UTF-8)"],["latin15","Western"]],"latin15"],["reencode","Reencode",[],"false"]],"current_folder":"/mnt/HDD/Pictures"},"context":{"parent_app_id":"org.gnome.Loupe"}}"#,
    r#"{"version":1,"kind":"save_files","title":"Export","options":{"current_folder":"/home/u","files":["report.pdf",[100,97,116,97,255,46,98,105,110]]}}"#,
    r#"{"version":1,"kind":"open_file"}"#,
];

/// The responses of §4.5, byte for byte.
const RESPONSES: [&str; 3] = [
    r#"{"version":1,"response":0,"results":{"uris":["file:///mnt/HDD/Pictures/a%20b.png"],"choices":[["encoding","utf8"],["reencode","true"]],"current_filter":["Images",[[0,"*.png"],[0,"*.[jJ][pP][gG]"],[1,"image/*"]]],"writable":true}}"#,
    r#"{"version":1,"response":1}"#,
    r#"{"version":1,"response":2,"error":"invalid request: missing field `kind` at line 1 column 14"}"#,
];

fn request(line: &str) -> Request {
    Request::from_json(line.as_bytes()).unwrap_or_else(|err| panic!("{line}: {err}"))
}

#[test]
fn golden_requests_round_trip() {
    // The first request is in the form the portal writes (it fills every top-level field), so
    // it comes back byte for byte; the others leave out fields a reader defaults.
    assert_eq!(request(REQUESTS[0]).to_json_line(), format!("{}\n", REQUESTS[0]));
    for line in REQUESTS {
        let request = request(line);
        assert_eq!(Request::from_json(request.to_json_line().as_bytes()).unwrap(), request);
        // What the frontend validated passes sanitising unchanged.
        let (clean, warnings) = request.clone().sanitize().unwrap();
        assert_eq!(clean, request);
        assert!(warnings.is_empty(), "{line}: {warnings:?}");
    }
}

#[test]
fn golden_requests_read_as_meant() {
    let open = request(REQUESTS[0]);
    assert_eq!(open.kind, RequestKind::OpenFile);
    assert_eq!(open.app_id, "");
    assert_eq!(open.context.parent_app_id.as_deref(), Some("org.gnome.Loupe"));
    assert_eq!(open.options.multiple, Some(true));
    assert_eq!(open.options.directory, None);
    let filters = open.options.filters.as_ref().unwrap();
    assert_eq!(filters[1], ("All files".to_owned(), vec![(0, "*".to_owned())]));
    assert_eq!(open.options.current_filter.as_ref(), Some(&filters[0]));
    let choices = open.options.choices.as_ref().unwrap();
    assert_eq!(choices[0].3, "latin15");
    assert!(choices[1].2.is_empty(), "a boolean choice has no options");
    assert_eq!(
        open.options.current_folder,
        Some(FsPath::Utf8("/mnt/HDD/Pictures".into()))
    );

    let export = request(REQUESTS[1]);
    assert_eq!(export.kind, RequestKind::SaveFiles);
    let files = export.options.files.unwrap();
    assert_eq!(files[0], FsPath::Utf8("report.pdf".into()));
    assert_eq!(files[1].as_bytes(), b"data\xff.bin");

    assert_eq!(request(REQUESTS[2]), Request::new(RequestKind::OpenFile));
}

#[test]
fn golden_responses_round_trip() {
    for line in RESPONSES {
        let response = Response::from_json(line.as_bytes()).unwrap_or_else(|err| panic!("{line}: {err}"));
        assert_eq!(response.to_json_line(), format!("{line}\n"));
    }
}

#[test]
fn golden_responses_are_what_the_chooser_writes() {
    let open = request(REQUESTS[0]);
    let results = Results {
        uris: Some(vec![skarn_file_chooser::uri::file_uri(
            "/mnt/HDD/Pictures/a b.png".as_ref(),
        )
        .unwrap()]),
        choices: Some(vec![
            ("encoding".into(), "utf8".into()),
            ("reencode".into(), "true".into()),
        ]),
        current_filter: open.options.current_filter.clone(),
        writable: Some(true),
    };
    assert_eq!(Response::success(results).to_json_line(), format!("{}\n", RESPONSES[0]));
    assert_eq!(Response::cancelled().to_json_line(), format!("{}\n", RESPONSES[1]));
    let err = Request::from_json(br#"{"version": 1}"#).unwrap_err();
    assert_eq!(
        Response::error(err.to_string()).to_json_line(),
        format!("{}\n", RESPONSES[2])
    );
}

/// The binary, spawned as the portal spawns it (the binary exists with the `ui` feature).
#[cfg(feature = "ui")]
mod cli {
    use std::ffi::OsStr;
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Output, Stdio};

    use skarn_file_chooser::ipc::{Response, MAX_REQUEST_BYTES};

    use super::REQUESTS;

    const CANCELLED: &str = "{\"version\":1,\"response\":1}\n";

    /// The chooser with `args`, stdin, stdout and stderr piped, without a Wayland display, with
    /// the default log filter and without the startup trace, whatever the environment of the
    /// test.
    fn spawn(args: &[&str]) -> Child {
        spawn_with(args, &[])
    }

    /// [`spawn`], with the variables `env` set.
    fn spawn_with(args: &[&str], env: &[(&str, &OsStr)]) -> Child {
        Command::new(env!("CARGO_BIN_EXE_skarn-file-chooser"))
            .args(args)
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("WAYLAND_SOCKET")
            .env_remove("SKARN_FILE_CHOOSER_LOG")
            .env_remove("SKARN_FC_TRACE_STARTUP")
            .envs(env.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("the chooser starts")
    }

    /// Runs the chooser with `args` and `stdin` written to it and closed.
    fn run(args: &[&str], stdin: &[u8]) -> Output {
        run_with(args, stdin, &[])
    }

    /// [`run`], with the variables `env` set.
    fn run_with(args: &[&str], stdin: &[u8], env: &[(&str, &OsStr)]) -> Output {
        let mut child = spawn_with(args, env);
        let mut pipe = child.stdin.take().unwrap();
        let stdin = stdin.to_vec();
        // From a thread: the chooser stops reading a request that is too large and answers
        // while the rest is still being written.
        let writer = std::thread::spawn(move || {
            let _ = pipe.write_all(&stdin);
        });
        let output = child.wait_with_output().unwrap();
        writer.join().unwrap();
        output
    }

    /// The one line on stdout, checked to be exactly one line and parsed.
    fn response(output: &Output) -> Response {
        let stdout = std::str::from_utf8(&output.stdout).expect("stdout is UTF-8");
        assert!(
            stdout.ends_with('\n') && stdout.matches('\n').count() == 1,
            "stdout is not one line: {stdout:?}\nstderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Response::from_json(stdout.as_bytes()).expect("the line is a response")
    }

    /// The status and the error of a response-2 answer.
    fn failure(output: &Output) -> (Option<i32>, String) {
        let response = response(output);
        assert_eq!(response.response, Response::OTHER, "{response:?}");
        assert!(response.results.is_empty());
        (output.status.code(), response.error.expect("a response 2 says why"))
    }

    fn example_requests() -> Vec<PathBuf> {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/requests");
        let mut paths: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
            .collect();
        paths.sort();
        assert!(paths.len() >= 4, "{paths:?}");
        paths
    }

    #[test]
    fn check_answers_cancelled_without_a_display() {
        for line in REQUESTS {
            let output = run(&["--check"], line.as_bytes());
            assert_eq!(output.status.code(), Some(0), "{line}");
            assert_eq!(String::from_utf8_lossy(&output.stdout), CANCELLED);
        }
    }

    #[test]
    fn every_example_request_passes_check() {
        for path in example_requests() {
            let json = std::fs::read(&path).unwrap();
            let output = run(&["--check"], &json);
            assert_eq!(
                output.status.code(),
                Some(0),
                "{}: {}",
                path.display(),
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(String::from_utf8_lossy(&output.stdout), CANCELLED);
            assert!(
                !String::from_utf8_lossy(&output.stderr).contains("sanitised"),
                "{}",
                path.display()
            );

            let output = run(&["--check", "--request", path.to_str().unwrap()], b"");
            assert_eq!(output.status.code(), Some(0), "{}", path.display());
            assert_eq!(String::from_utf8_lossy(&output.stdout), CANCELLED);
        }
    }

    #[test]
    fn check_prints_the_sanitised_request() {
        let output = run(
            &["--check"],
            br#"{"version":1,"kind":"save_files","options":{"files":["../../.profile"]}}"#,
        );
        assert_eq!(output.status.code(), Some(0));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("request sanitised: options.files[0]"), "{stderr}");
        assert!(stderr.contains("\".profile\"") && !stderr.contains("../"), "{stderr}");
    }

    #[test]
    fn a_bad_request_is_answered_with_status_1() {
        let cases: [(&[u8], &str); 6] = [
            (b"garbage", "invalid request: expected value"),
            (b"", "invalid request: EOF while parsing"),
            (b"{\"version\":1}", "invalid request: missing field `kind`"),
            (b"{\"version\":2,\"kind\":\"open_file\"}", "unsupported IPC version 2"),
            (
                b"{\"version\":1,\"kind\":\"open_uri\"}",
                "invalid request: unknown variant `open_uri`",
            ),
            (
                b"{\"version\":1,\"kind\":\"save_files\",\"options\":{\"files\":[\"..\"]}}",
                "invalid file name",
            ),
        ];
        for (stdin, error) in cases {
            for args in [&["--check"][..], &[]] {
                let (status, message) = failure(&run(args, stdin));
                assert_eq!(status, Some(1), "{message}");
                assert!(message.starts_with(error), "{message:?} does not start with {error:?}");
            }
        }
    }

    #[test]
    fn a_request_over_4_mib_is_refused() {
        let mut json = REQUESTS[2].as_bytes().to_vec();
        json.resize(MAX_REQUEST_BYTES + 1, b' ');
        let (status, message) = failure(&run(&["--check"], &json));
        assert_eq!(status, Some(1));
        assert_eq!(message, "request larger than 4 MiB");
    }

    #[test]
    fn an_unreadable_request_file_is_answered_with_status_1() {
        let (status, message) = failure(&run(&["--check", "--request", "examples/requests/missing.json"], b""));
        assert_eq!(status, Some(1));
        assert!(message.starts_with("cannot read the request"), "{message}");
    }

    #[test]
    fn a_bad_command_line_is_answered_with_status_1() {
        let (status, message) = failure(&run(&["--wat"], REQUESTS[2].as_bytes()));
        assert_eq!(status, Some(1));
        assert_eq!(message, "unknown argument \"--wat\"");
    }

    #[test]
    fn without_a_display_the_dialog_cannot_start() {
        let (status, message) = failure(&run(&[], REQUESTS[0].as_bytes()));
        assert_eq!(status, Some(2));
        assert!(
            message.contains("WAYLAND_SOCKET") && message.contains("WAYLAND_DISPLAY"),
            "{message}"
        );
    }

    /// Without the check before the dialog starts, iced's event loop would panic: status 101.
    #[test]
    fn a_display_without_a_compositor_is_status_2() {
        let runtime_dir = tempfile::tempdir().unwrap();
        let env = [
            ("XDG_RUNTIME_DIR", runtime_dir.path().as_os_str()),
            ("WAYLAND_DISPLAY", OsStr::new("wayland-gone")),
        ];
        let (status, message) = failure(&run_with(&[], REQUESTS[0].as_bytes(), &env));
        assert_eq!(status, Some(2), "{message}");
        assert!(
            message.starts_with("cannot connect to the Wayland display /"),
            "{message}"
        );

        // The dialog socket the portal hands down, but the request's pipe instead.
        let env = [("WAYLAND_SOCKET", OsStr::new("0"))];
        let (status, message) = failure(&run_with(&[], REQUESTS[0].as_bytes(), &env));
        assert_eq!(status, Some(2), "{message}");
        assert!(
            message.starts_with("WAYLAND_SOCKET=0 is not a socket but pipe:"),
            "{message}"
        );
    }

    #[test]
    fn the_startup_trace_logs_the_steps_it_reaches() {
        let env = [("SKARN_FC_TRACE_STARTUP", OsStr::new("1"))];
        let output = run_with(&[], REQUESTS[0].as_bytes(), &env);
        assert_eq!(output.status.code(), Some(2));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("startup: request read at "), "{stderr}");

        let output = run(&[], REQUESTS[0].as_bytes());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!stderr.contains("startup:"), "{stderr}");
    }

    #[test]
    fn a_closed_stdout_is_status_3() {
        let mut child = spawn(&["--check"]);
        // The portal is gone before the answer is written.
        drop(child.stdout.take());
        child.stdin.take().unwrap().write_all(REQUESTS[2].as_bytes()).unwrap();
        let output = child.wait_with_output().unwrap();
        assert_eq!(
            output.status.code(),
            Some(3),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn version() {
        let output = run(&["--version"], b"");
        assert_eq!(output.status.code(), Some(0));
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            format!("skarn-file-chooser {} (IPC version 1)\n", env!("CARGO_PKG_VERSION"))
        );
    }
}
