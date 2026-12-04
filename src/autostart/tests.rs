//! Autostart: which entries run and as what, on directories the tests write. One test starts
//! programs for real, from such a directory; none reads the machine's own autostart entries.

use std::{
    ffi::OsString,
    os::unix::fs::PermissionsExt,
    time::{Duration, Instant},
};

use super::*;
use crate::input::seat_tests::{Harness, Watchdog};

/// A directory of the test's own, empty.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("skarn-test-autostart-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write(dir: &Path, name: &str, text: &str) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, text).unwrap();
    path
}

fn os(text: &str) -> OsString {
    OsString::from(text)
}

#[test]
fn the_users_directory_comes_before_the_systems() {
    let paths = |home: Option<&str>, user: Option<&str>, dirs: Option<&str>| {
        let (home, user, dirs) = (home.map(os), user.map(os), dirs.map(os));
        directories(user.as_deref(), home.as_deref(), dirs.as_deref())
            .into_iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(paths(Some("/home/u"), None, None), ["/home/u/.config/autostart", "/etc/xdg/autostart"]);
    assert_eq!(
        paths(Some("/home/u"), Some("/cfg"), Some("/a:/b")),
        ["/cfg/autostart", "/a/autostart", "/b/autostart"]
    );
    // Relative paths are not paths the specification lets a variable hold.
    assert_eq!(
        paths(Some("/home/u"), Some("cfg"), Some("a:")),
        ["/home/u/.config/autostart", "/etc/xdg/autostart"]
    );
    assert_eq!(paths(None, None, Some("")), ["/etc/xdg/autostart"]);
    // The same directory twice is one directory.
    assert_eq!(paths(None, Some("/etc/xdg"), Some("/etc/xdg:/x")), ["/etc/xdg/autostart", "/x/autostart"]);
}

#[test]
fn a_file_replaces_the_files_of_its_name_listed_later() {
    let root = scratch("scan");
    let (user, system, missing) = (root.join("user"), root.join("system"), root.join("missing"));
    write(&user, "b.desktop", "user");
    write(&system, "b.desktop", "system");
    write(&system, "a.desktop", "system");
    write(&system, "notes.txt", "not an entry");
    write(&system, "c.desktop.bak", "not an entry");
    std::fs::create_dir_all(system.join("dir.desktop")).unwrap();
    let files = scan(&[user.clone(), missing, system.clone()]);
    assert_eq!(
        files.into_iter().collect::<Vec<_>>(),
        [
            ("a.desktop".to_owned(), system.join("a.desktop")),
            ("b.desktop".to_owned(), user.join("b.desktop")),
        ]
    );
    std::fs::remove_dir_all(root).unwrap();
}

fn words(exec: &str) -> Result<Vec<String>, String> {
    exec_words(
        exec,
        &Fields {
            name: "The Name",
            icon: Some("the-icon"),
            file: "/etc/xdg/autostart/x.desktop",
        },
    )
}

#[test]
fn an_exec_line_is_split_and_its_field_codes_filled_in() {
    assert_eq!(words("nm-applet").unwrap(), ["nm-applet"]);
    assert_eq!(words("  a   b\tc ").unwrap(), ["a", "b", "c"]);
    // A quoted argument is one argument, and a backslash in it keeps what follows.
    assert_eq!(
        words(r#"sh -c "echo \"hi there\" \$HOME \\ \`x\`" last"#).unwrap(),
        ["sh", "-c", r#"echo "hi there" $HOME \ `x`"#, "last"]
    );
    assert_eq!(words(r#"prog "" x"#).unwrap(), ["prog", "", "x"]);
    assert_eq!(words(r#"pre"mid dle"post"#).unwrap(), ["premid dlepost"]);
    // Nothing is opened: the file and URL codes are nothing, and so are the deprecated ones.
    assert_eq!(words("app %U").unwrap(), ["app"]);
    assert_eq!(words("app %f --flag %F %u %d %D %n %N %v %m end").unwrap(), ["app", "--flag", "end"]);
    assert_eq!(words("app --open=%u").unwrap(), ["app", "--open="]);
    // The entry's own.
    assert_eq!(words("app %i x").unwrap(), ["app", "--icon", "the-icon", "x"]);
    assert_eq!(words("app --name=%c").unwrap(), ["app", "--name=The Name"]);
    assert_eq!(words("app %k").unwrap(), ["app", "/etc/xdg/autostart/x.desktop"]);
    assert_eq!(words("app 100%%").unwrap(), ["app", "100%"]);
    let no_icon = Fields {
        name: "n",
        icon: None,
        file: "f",
    };
    assert_eq!(exec_words("app %i x", &no_icon).unwrap(), ["app", "x"]);

    assert!(words("").is_err());
    assert!(words("   ").is_err());
    assert!(words("%U").is_err(), "no program is left");
    assert!(words(r#"app "open"#).is_err());
    assert!(words(r#"app "open\"#).is_err());
    assert!(words("app %z").is_err());
    assert!(words("app %").is_err());
}

const DESKTOPS: &[&str] = &["skarn"];

fn decided(text: &str) -> Result<Entry, Skip> {
    decide(Path::new("/etc/xdg/autostart/some-app.desktop"), text, DESKTOPS, |program| program == "there")
}

#[test]
fn an_entry_runs_unless_it_says_otherwise() {
    let entry = decided("[Desktop Entry]\nType=Application\nName=Some App\nExec=some-app --tray\n").unwrap();
    assert_eq!(
        entry,
        Entry {
            name: "Some App".into(),
            argv: vec!["some-app".into(), "--tray".into()],
            cwd: None,
            terminal: false,
        }
    );
    // Everything it may carry.
    let entry = decided(
        "# a comment\n\n[Desktop Entry]\nType=Application\nName[sv]=Nagon app\nExec=app\\sone %c\nIcon=ic\n\
         Path=/var/tmp\nTerminal=true\nTryExec=there\nOnlyShowIn=GNOME;skarn;\nNotShowIn=KDE;\nHidden=false\n\
         X-GNOME-Autostart-enabled=true\n\n[Desktop Action other]\nExec=never\nName=Never\n",
    )
    .unwrap();
    assert_eq!(
        entry,
        Entry {
            // Only `Name[sv]` is there: the file's name it is.
            name: "some-app".into(),
            argv: vec!["app".into(), "one".into(), "some-app".into()],
            cwd: Some("/var/tmp".into()),
            terminal: true,
        }
    );
    // Hand-written entries leave the type out.
    assert!(decided("[Desktop Entry]\nExec=x\n").is_ok());
    // The first of two is the one read.
    assert_eq!(decided("[Desktop Entry]\nExec=first\nExec=second\n").unwrap().argv, ["first"]);

    let skip = |text: &str| decided(text).unwrap_err();
    assert_eq!(skip(""), Skip::NotAnApplication);
    assert_eq!(skip("[Other]\nExec=x\n"), Skip::NotAnApplication);
    assert_eq!(skip("[Desktop Entry]\nType=Link\nURL=x\n"), Skip::NotAnApplication);
    assert_eq!(skip("[Desktop Entry]\nExec=x\nHidden=true\n"), Skip::Hidden);
    assert_eq!(skip("[Desktop Entry]\nExec=x\nX-GNOME-Autostart-enabled=false\n"), Skip::Disabled);
    assert_eq!(skip("[Desktop Entry]\nExec=x\nOnlyShowIn=GNOME;KDE;\n"), Skip::OnlyShowIn);
    assert_eq!(skip("[Desktop Entry]\nExec=x\nOnlyShowIn=\n"), Skip::OnlyShowIn);
    assert_eq!(skip("[Desktop Entry]\nExec=x\nNotShowIn=KDE;skarn\n"), Skip::NotShowIn);
    assert_eq!(skip("[Desktop Entry]\nExec=x\nTryExec=gone\n"), Skip::TryExec("gone".into()));
    assert!(matches!(skip("[Desktop Entry]\nName=x\n"), Skip::Exec(_)));
    assert!(matches!(skip("[Desktop Entry]\nExec=\n"), Skip::Exec(_)));
    assert!(matches!(skip("[Desktop Entry]\nExec=a \"b\n"), Skip::Exec(_)));
    // Every reason has words for the log.
    assert!(!skip("[Desktop Entry]\nExec=x\nTryExec=gone\n").to_string().is_empty());

    // The desktops are those of XDG_CURRENT_DESKTOP, every one of them.
    let on = |desktops: &[&str], text: &str| decide(Path::new("/x/a.desktop"), text, desktops, |_| true).is_ok();
    assert!(on(&["skarn", "wlroots"], "[Desktop Entry]\nExec=x\nOnlyShowIn=wlroots;\n"));
    assert!(!on(&["skarn", "wlroots"], "[Desktop Entry]\nExec=x\nNotShowIn=wlroots;\n"));
    assert!(!on(&["skarn"], "[Desktop Entry]\nExec=x\nOnlyShowIn=Skarn;\n"), "names are compared as written");
}

#[test]
fn a_tryexec_program_is_looked_for_as_a_shell_would() {
    let root = scratch("tryexec");
    let bin = root.join("bin");
    let program = write(&bin, "prog", "#!/bin/sh\n");
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    let plain = write(&bin, "data", "not a program\n");
    std::fs::set_permissions(&plain, std::fs::Permissions::from_mode(0o644)).unwrap();
    let path = std::env::join_paths([root.join("empty"), bin.clone()]).unwrap();

    assert!(installed("prog", Some(&path)));
    assert!(!installed("data", Some(&path)), "not executable");
    assert!(!installed("nothing", Some(&path)));
    assert!(!installed("prog", None));
    assert!(installed(&program.to_string_lossy(), None));
    assert!(!installed(&plain.to_string_lossy(), Some(&path)));
    assert!(!installed(&bin.to_string_lossy(), Some(&path)), "a directory is not a program");
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn check_config_says_what_would_run() {
    assert_eq!(
        describe(true, &["a.desktop".to_owned(), "b.desktop".to_owned()], 4),
        "2 to run: a.desktop, b.desktop; 4 left alone (hidden, for other desktops, or not installed)"
    );
    assert_eq!(
        describe(true, &[], 0),
        "0 to run: none; 0 left alone (hidden, for other desktops, or not installed)"
    );
    assert_eq!(describe(false, &["a.desktop".to_owned()], 4), "off ([general] autostart = false)");
}

/// The lines programs wrote to `out`, once `lines` are there or after `within`.
fn written(out: &Path, lines: usize, within: Duration) -> Vec<String> {
    let deadline = Instant::now() + within;
    loop {
        let mut seen: Vec<String> = std::fs::read_to_string(out)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect();
        if seen.len() >= lines || Instant::now() >= deadline {
            seen.sort();
            return seen;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn the_entries_that_run_are_listed_with_the_ones_that_do_not() {
    let root = scratch("entries");
    let (user, system) = (root.join("user"), root.join("system"));
    write(&system, "applet.desktop", "[Desktop Entry]\nType=Application\nName=Applet\nExec=applet\n");
    write(&system, "kde-thing.desktop", "[Desktop Entry]\nExec=kde-thing\nOnlyShowIn=KDE;\n");
    write(&system, "sync.desktop", "[Desktop Entry]\nExec=sync-client\n");
    // The user switched the system's sync client off, and has a program of their own.
    write(&user, "sync.desktop", "[Desktop Entry]\nHidden=true\n");
    write(&user, "chat.desktop", "[Desktop Entry]\nName=Chat\nExec=chat --minimized %U\n");
    let Found { run, skipped } = entries(&[user, system], DESKTOPS, |_| true);
    let run: Vec<(String, Vec<String>)> = run.into_iter().map(|(file, entry)| (file, entry.argv)).collect();
    assert_eq!(
        run,
        [
            ("applet.desktop".to_owned(), vec!["applet".to_owned()]),
            ("chat.desktop".to_owned(), vec!["chat".to_owned(), "--minimized".to_owned()]),
        ]
    );
    assert_eq!(
        skipped,
        [
            ("kde-thing.desktop".to_owned(), Skip::OnlyShowIn),
            ("sync.desktop".to_owned(), Skip::Hidden),
        ]
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_session_starts_its_entries_once_and_a_test_compositor_none() {
    let _watchdog = Watchdog::new("a_session_starts_its_entries_once_and_a_test_compositor_none");
    let Some(mut harness) = Harness::new() else {
        return;
    };
    // Nothing arms it but a session on real hardware: no test starts the machine's entries.
    assert!(!harness.state.autostart.armed);
    assert!(crate::config::Config::default().general.autostart, "on unless switched off");
    harness.state.run_autostart();

    let root = scratch("run");
    let (user, system, out, cwd) = (root.join("user"), root.join("system"), root.join("out"), root.join("cwd"));
    std::fs::create_dir_all(&cwd).unwrap();
    let append = |line: &str| format!("sh -c \"echo {line} >> '{}'\"", out.display());
    write(&system, "one.desktop", &format!("[Desktop Entry]\nType=Application\nName=One\nExec={}\n", append("one")));
    write(&system, "two.desktop", &format!("[Desktop Entry]\nExec={}\n", append("two")));
    write(&user, "two.desktop", "[Desktop Entry]\nHidden=true\n");
    write(&system, "other.desktop", &format!("[Desktop Entry]\nExec={}\nOnlyShowIn=GNOME;\n", append("other")));
    write(&system, "missing.desktop", &format!("[Desktop Entry]\nExec={}\nTryExec=/nowhere/at/all\n", append("missing")));
    write(&system, "broken.desktop", "[Desktop Entry]\nExec=/nowhere/at/all --flag\n");
    write(
        &user,
        "where.desktop",
        &format!("[Desktop Entry]\nExec=sh -c \"pwd >> '{}'\"\nPath={}\n", out.display(), cwd.display()),
    );
    harness.state.run_autostart_from(&[user, system]);
    assert_eq!(
        written(&out, 2, Duration::from_secs(10)),
        [cwd.to_string_lossy().into_owned(), "one".to_owned()]
    );
    // And nothing more comes.
    assert_eq!(written(&out, 3, Duration::from_millis(300)).len(), 2);
    std::fs::remove_dir_all(root).unwrap();
}
