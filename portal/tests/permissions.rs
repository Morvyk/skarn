//! `xdg-desktop-portal-skarn permissions list|revoke` against a permission store of the test's
//! own on a private bus, standing in for xdg-permission-store, and a shortcut store in a
//! temporary config directory: what is listed, without a window's title or a monitor's
//! identity; what revoke forgets, and what it leaves (other portals' entries, other
//! applications' permissions); what happens without a permission store; and a running portal
//! asking again for the shortcuts of an application that was revoked.
//!
//! Nothing reaches the desktop's session bus, permission store or configuration.

mod common;

use std::collections::{BTreeMap, HashMap};
use std::process::{Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use common::*;
use tokio::sync::oneshot;
use xdg_desktop_portal_skarn::dbus::options::Results;
use xdg_desktop_portal_skarn::dbus::{self, PORTAL_PATH};
use xdg_desktop_portal_skarn::media::api::{
    Assignment, Capabilities, CursorMode, MediaCommand, PersistedSource, Registration, ShortcutsDialogOutcome,
    SourceTypes,
};
use xdg_desktop_portal_skarn::screencast::restore::{self, CursorChoice, RestoreV1, RestoredSource};
use xdg_desktop_portal_skarn::shortcuts::{self, store};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};
use zbus::{Connection, interface};

const OBS: &str = "com.obsproject.Studio";
const FIREFOX: &str = "org.mozilla.firefox";

/// What a permission store entry holds: the permissions of each application, and the data.
type Entry = (HashMap<String, Vec<String>>, OwnedValue);

/// The `screencast` table of the fake permission store, by id, and the calls that changed it.
#[derive(Clone, Default)]
struct Table {
    entries: Arc<Mutex<BTreeMap<String, Entry>>>,
    changes: Arc<Mutex<Vec<String>>>,
    /// Entries a change of which fails, as when the store cannot write its table.
    refused: Arc<Mutex<Vec<String>>>,
    /// Entries the frontend gives a new id, by old id, just before they are changed: it replaces
    /// an entry with a new one, under a new token, each time an application restores it.
    renamed: Arc<Mutex<HashMap<String, String>>>,
}

impl Table {
    fn insert(&self, id: &str, apps: &[&str], data: Value<'_>) {
        let permissions = apps
            .iter()
            .map(|app| (app.to_string(), vec!["yes".to_owned()]))
            .collect();
        let entry = (permissions, OwnedValue::try_from(data).unwrap());
        self.entries.lock().unwrap().insert(id.to_owned(), entry);
    }

    /// Each entry's applications, by id.
    fn apps(&self) -> BTreeMap<String, Vec<String>> {
        let entries = self.entries.lock().unwrap();
        entries
            .iter()
            .map(|(id, (permissions, _))| {
                let mut apps: Vec<String> = permissions.keys().cloned().collect();
                apps.sort();
                (id.clone(), apps)
            })
            .collect()
    }

    fn changes(&self) -> Vec<String> {
        self.changes.lock().unwrap().clone()
    }
}

/// The errors xdg-permission-store answers, whose messages name the entry: `No entry for <id>`.
#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.freedesktop.portal.Error")]
enum StoreError {
    #[zbus(error)]
    ZBus(zbus::Error),
    NotFound(String),
    Failed(String),
}

/// The permission store's methods the tools use, on [`Table`] as its `screencast` table; any
/// other table is empty.
struct FakePermissionStore(Table);

impl FakePermissionStore {
    fn not_found(id: &str) -> StoreError {
        StoreError::NotFound(format!("No entry for {id}"))
    }

    /// What the store does before it changes the entry `id`: the frontend may have given it a
    /// new id, or the change may fail.
    fn before_change(&self, id: &str) -> Result<(), StoreError> {
        if let Some(new) = self.0.renamed.lock().unwrap().remove(id) {
            let mut entries = self.0.entries.lock().unwrap();
            let entry = entries.remove(id).unwrap();
            entries.insert(new, entry);
        }
        if self.0.refused.lock().unwrap().iter().any(|refused| refused == id) {
            return Err(StoreError::Failed(format!("Unable to write the entry {id}")));
        }
        Ok(())
    }
}

#[interface(name = "org.freedesktop.impl.portal.PermissionStore")]
impl FakePermissionStore {
    fn list(&self, table: &str) -> Vec<String> {
        if table != "screencast" {
            return Vec::new();
        }
        self.0.entries.lock().unwrap().keys().cloned().collect()
    }

    fn lookup(&self, table: &str, id: &str) -> Result<(HashMap<String, Vec<String>>, OwnedValue), StoreError> {
        let entries = self.0.entries.lock().unwrap();
        let (permissions, data) = entries
            .get(id)
            .filter(|_| table == "screencast")
            .ok_or_else(|| Self::not_found(id))?;
        Ok((permissions.clone(), data.try_clone().unwrap()))
    }

    fn delete(&self, table: &str, id: &str) -> Result<(), StoreError> {
        self.0.changes.lock().unwrap().push(format!("Delete {table} {id}"));
        self.before_change(id)?;
        match self.0.entries.lock().unwrap().remove(id) {
            Some(_) => Ok(()),
            None => Err(Self::not_found(id)),
        }
    }

    fn delete_permission(&self, table: &str, id: &str, app: &str) -> Result<(), StoreError> {
        self.0
            .changes
            .lock()
            .unwrap()
            .push(format!("DeletePermission {table} {id} {app}"));
        self.before_change(id)?;
        let mut entries = self.0.entries.lock().unwrap();
        let (permissions, _) = entries.get_mut(id).ok_or_else(|| Self::not_found(id))?;
        permissions.remove(app);
        Ok(())
    }
}

/// Serves `table` as the permission store on `bus`; stops with the returned connection.
async fn serve_permission_store(bus: &PrivateBus, table: Table) -> Connection {
    let conn = bus.connect().await;
    conn.object_server()
        .at(
            "/org/freedesktop/impl/portal/PermissionStore",
            FakePermissionStore(table),
        )
        .await
        .unwrap();
    conn.request_name("org.freedesktop.impl.portal.PermissionStore")
        .await
        .unwrap();
    conn
}

/// Restore data of this portal for `app_id`, sharing `sources`.
fn ours(app_id: &str, sources: Vec<PersistedSource>) -> Value<'static> {
    let restore = RestoreV1 {
        app_id: app_id.into(),
        types: SourceTypes::MONITOR | SourceTypes::WINDOW,
        cursor: CursorChoice {
            visible: false,
            asked: CursorMode::Hidden,
        },
        sources: sources
            .into_iter()
            .enumerate()
            .map(|(index, source)| RestoredSource {
                id: index.to_string(),
                source,
            })
            .collect(),
        issued: 1_790_000_000,
    };
    restore::encode(&restore).unwrap()
}

fn dell() -> PersistedSource {
    PersistedSource::Output {
        connector: "DP-1".into(),
        make: "DEL".into(),
        model: "DELL U2723QE".into(),
        serial: "7XK2F83".into(),
        unique: true,
    }
}

fn window(app_id: &str, title: &str) -> PersistedSource {
    PersistedSource::Window {
        app_id: app_id.into(),
        title: title.into(),
        identifier: "f3a9e1".into(),
    }
}

/// The table as the tests begin: OBS remembers a monitor and a window, and all monitors, which
/// Firefox may use too, and has an entry of another desktop's portal; Firefox remembers a
/// window, and a host application all monitors.
fn table() -> Table {
    let table = Table::default();
    table.insert(
        "t-obs",
        &[OBS],
        ours(OBS, vec![dell(), window("org.gnome.Nautilus", "Secret plans")]),
    );
    table.insert("t-gnome", &[OBS], Value::from(("GNOME", 1u32, Value::from(7u32))));
    table.insert(
        "t-shared",
        &[OBS, FIREFOX],
        ours(OBS, vec![PersistedSource::AllOutputs]),
    );
    table.insert(
        "t-firefox",
        &[FIREFOX],
        ours(FIREFOX, vec![window(FIREFOX, "Bank — Mozilla Firefox")]),
    );
    table.insert("t-host", &[""], ours("", vec![PersistedSource::AllOutputs]));
    table
}

/// OBS's shortcuts, and one of another application.
fn store_shortcuts(dirs: &Dirs) {
    let entry = |description: &str, trigger: &str, trigger_description: &str| store::Entry {
        description: description.into(),
        trigger: trigger.into(),
        trigger_description: trigger_description.into(),
    };
    let mut assignments = store::Assignments::new();
    let obs = assignments.entry(OBS.into()).or_default();
    obs.insert(
        "record".into(),
        entry("Start recording", "Super+Shift+r", "Super+Shift+R"),
    );
    obs.insert("talk".into(), entry("Push to talk", "", ""));
    let other = assignments.entry("org.example.Other".into()).or_default();
    other.insert("go".into(), entry("Go", "Ctrl+Alt+g", "Ctrl+Alt+G"));
    std::fs::create_dir_all(dirs.shortcuts_file().parent().unwrap()).unwrap();
    std::fs::write(dirs.shortcuts_file(), store::render(&assignments)).unwrap();
}

fn stored(dirs: &Dirs) -> store::Assignments {
    store::parse(&std::fs::read_to_string(dirs.shortcuts_file()).unwrap()).unwrap()
}

/// Runs `permissions ARGS` with the session bus `bus` and its files in `dirs`.
async fn permissions(dirs: &Dirs, bus: &PrivateBus, args: &[&str]) -> Output {
    let mut command = portal(dirs);
    command
        .arg("permissions")
        .args(args)
        .env("DBUS_SESSION_BUS_ADDRESS", bus.address())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let run = tokio::process::Command::from(command).output();
    within("the permissions tool", run).await.unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// `list` shows what each application may do without asking: its remembered screencasts, by
/// what they share (monitors by connector, windows by application, never a title or a
/// monitor's identity), other portals' entries as such, and its shortcuts with their triggers.
/// `list APP_ID` shows one application.
#[tokio::test]
async fn list_names_what_is_remembered_without_titles_or_identities() {
    let bus = PrivateBus::start();
    let dirs = Dirs::new();
    let _store = serve_permission_store(&bus, table()).await;
    store_shortcuts(&dirs);

    let output = permissions(&dirs, &bus, &["list"]).await;
    assert_eq!(output.status.code(), Some(0), "stderr:\n{}", stderr(&output));
    let listed = stdout(&output);
    assert_eq!(
        listed,
        "\"\" (applications without an app id)\n  \
         screencast: all monitors (remembered 2026-09-21)\n\
         com.obsproject.Studio\n  \
         screencast of another portal (GNOME), which revoke leaves alone\n  \
         screencast: monitor DP-1, a window of org.gnome.Nautilus (remembered 2026-09-21)\n  \
         screencast: all monitors (remembered 2026-09-21)\n  \
         shortcut record: Super+Shift+R (Start recording)\n  \
         shortcut talk: unassigned (Push to talk)\n\
         org.example.Other\n  \
         shortcut go: Ctrl+Alt+G (Go)\n\
         org.mozilla.firefox\n  \
         screencast: a window of org.mozilla.firefox (remembered 2026-09-21)\n  \
         screencast: all monitors (remembered 2026-09-21)\n"
    );
    for private in ["Secret plans", "Bank", "DELL", "DEL ", "7XK2F83", "f3a9e1", "t-obs"] {
        assert!(!listed.contains(private), "{private:?} was listed");
    }
    assert_eq!(stderr(&output), "");

    let output = permissions(&dirs, &bus, &["list", FIREFOX]).await;
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        stdout(&output),
        "org.mozilla.firefox\n  \
         screencast: a window of org.mozilla.firefox (remembered 2026-09-21)\n  \
         screencast: all monitors (remembered 2026-09-21)\n"
    );
    let output = permissions(&dirs, &bus, &["list", "org.example.Nobody"]).await;
    assert_eq!(stdout(&output), "org.example.Nobody: nothing is remembered\n");
}

/// `revoke` forgets an application's screencasts of this portal (an entry only it may use goes,
/// from one it shares only its permission) and its shortcuts; another portal's entries and the
/// other applications' permissions and shortcuts stay. Revoked again, there is nothing left.
#[tokio::test]
async fn revoke_forgets_the_applications_screencasts_and_shortcuts() {
    let bus = PrivateBus::start();
    let dirs = Dirs::new();
    let table = table();
    let _store = serve_permission_store(&bus, table.clone()).await;
    store_shortcuts(&dirs);

    let output = permissions(&dirs, &bus, &["revoke", OBS]).await;
    assert_eq!(output.status.code(), Some(0), "stderr:\n{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        "com.obsproject.Studio: forgot 2 remembered screencasts and 2 global shortcuts\n\
         A running portal lets go of the shortcuts at its next GlobalShortcuts call.\n"
    );
    assert_eq!(
        table.changes(),
        [
            "Delete screencast t-obs",
            "DeletePermission screencast t-shared com.obsproject.Studio"
        ]
    );
    let apps = |apps: &[&str]| apps.iter().map(|app| app.to_string()).collect::<Vec<_>>();
    assert_eq!(
        table.apps(),
        BTreeMap::from([
            ("t-firefox".to_owned(), apps(&[FIREFOX])),
            ("t-gnome".to_owned(), apps(&[OBS])),
            ("t-host".to_owned(), apps(&[""])),
            ("t-shared".to_owned(), apps(&[FIREFOX])),
        ])
    );
    let left = stored(&dirs);
    assert_eq!(left.keys().collect::<Vec<_>>(), ["org.example.Other"]);

    let output = permissions(&dirs, &bus, &["revoke", OBS]).await;
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(stdout(&output), "com.obsproject.Studio: nothing to forget\n");

    // Host applications are revoked together, by the empty app id.
    let output = permissions(&dirs, &bus, &["revoke", ""]).await;
    assert_eq!(
        stdout(&output),
        "\"\" (applications without an app id): forgot 1 remembered screencast and 0 global shortcuts\n"
    );
    assert!(!table.apps().contains_key("t-host"));
}

/// An entry the store fails to change does not stop `revoke`: the entries after it are revoked,
/// and it counts only what it forgot and exits 1. One that is gone when its turn comes was given
/// a new token by the frontend (an application restored it meanwhile), so the table is read
/// again and the new entry is revoked too. The store's error messages hold the ids, which are
/// the tokens applications restore with; none is printed.
#[tokio::test]
async fn revoke_goes_on_past_a_failure_and_prints_no_token() {
    let bus = PrivateBus::start();
    let dirs = Dirs::new();
    let table = Table::default();
    table.insert("token-a", &[OBS], ours(OBS, vec![dell()]));
    table.insert("token-b", &[OBS], ours(OBS, vec![PersistedSource::AllOutputs]));
    table.insert("token-c", &[OBS, FIREFOX], ours(OBS, vec![PersistedSource::AllOutputs]));
    table.insert("token-d", &[OBS], ours(OBS, vec![window(OBS, "OBS 32")]));
    table.refused.lock().unwrap().push("token-a".into());
    table.renamed.lock().unwrap().insert("token-b".into(), "token-z".into());
    let _store = serve_permission_store(&bus, table.clone()).await;

    let output = permissions(&dirs, &bus, &["revoke", OBS]).await;
    assert_eq!(output.status.code(), Some(1), "stderr:\n{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        "com.obsproject.Studio: forgot 3 remembered screencasts and 0 global shortcuts\n"
    );
    assert_eq!(
        table.changes(),
        [
            "Delete screencast token-a",
            "Delete screencast token-b",
            "DeletePermission screencast token-c com.obsproject.Studio",
            "Delete screencast token-d",
            "Delete screencast token-z",
        ]
    );
    let apps = |apps: &[&str]| apps.iter().map(|app| app.to_string()).collect::<Vec<_>>();
    assert_eq!(
        table.apps(),
        BTreeMap::from([
            ("token-a".to_owned(), apps(&[OBS])),
            ("token-c".to_owned(), apps(&[FIREFOX])),
        ])
    );
    let logged = stderr(&output);
    assert!(
        logged.contains(
            "cannot forget a remembered screencast in the permission store: \
             org.freedesktop.portal.Error.Failed: Unable to write the entry (its token); it is left"
        ),
        "{logged}"
    );
    for printed in [stdout(&output), logged] {
        assert!(!printed.contains("token-"), "a token was printed:\n{printed}");
    }

    // Nothing is left but the refused entry, which fails again: that is not "nothing to forget".
    let output = permissions(&dirs, &bus, &["revoke", OBS]).await;
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        stdout(&output),
        "com.obsproject.Studio: forgot 0 remembered screencasts and 0 global shortcuts\n"
    );
    assert!(!stderr(&output).contains("token-"), "{}", stderr(&output));
    table.refused.lock().unwrap().clear();
    let output = permissions(&dirs, &bus, &["revoke", OBS]).await;
    assert_eq!(output.status.code(), Some(0), "stderr:\n{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        "com.obsproject.Studio: forgot 1 remembered screencast and 0 global shortcuts\n"
    );
}

/// Without a permission store on the bus the screencasts can be neither listed nor revoked, and
/// the tools say so and exit 1; the shortcuts are listed and revoked all the same.
#[tokio::test]
async fn without_a_permission_store_the_shortcuts_are_still_handled() {
    let bus = PrivateBus::start();
    let dirs = Dirs::new();
    store_shortcuts(&dirs);

    let output = permissions(&dirs, &bus, &["list", OBS]).await;
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        stdout(&output),
        "com.obsproject.Studio\n  \
         shortcut record: Super+Shift+R (Start recording)\n  \
         shortcut talk: unassigned (Push to talk)\n"
    );
    assert!(stderr(&output).contains("permission store"), "{}", stderr(&output));

    let output = permissions(&dirs, &bus, &["revoke", OBS]).await;
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stdout(&output).starts_with("com.obsproject.Studio: forgot 0 remembered screencasts and 2 global shortcuts\n")
    );
    assert!(!stored(&dirs).contains_key(OBS));
}

/// A portal that runs while an application's shortcuts are revoked reads its store again at the
/// next call: it lets go of the grab, and asks the user again when the application binds the
/// shortcut once more.
#[tokio::test]
async fn a_revoked_application_is_asked_for_its_shortcuts_again() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let dirs = Dirs::new();
    let _store = serve_permission_store(&bus, Table::default()).await;
    let config = dbus::Config {
        capabilities: Capabilities {
            shortcuts: true,
            ..Capabilities::default()
        },
        shortcuts_store: Some(dirs.shortcuts_file()),
        ..config(None)
    };
    let mut portal = TestPortal::new(&bus, config).await;
    portal.start().await;
    let session = "/org/freedesktop/portal/desktop/session/1_42/s1";
    assert_eq!(create_session(&client, session).await.unwrap().0, 0);

    let (task, reply) = bind(&client, session, &mut portal.media).await;
    let allowed = Assignment {
        id: "record".into(),
        trigger: "Super+Shift+r".into(),
        trigger_description: "Super+Shift+R".into(),
    };
    reply.send(ShortcutsDialogOutcome::Done(vec![allowed])).unwrap();
    match portal.media.command().await {
        MediaCommand::RegisterShortcut { reply, .. } => reply
            .send(Registration::Registered {
                trigger: "Super+Shift+r".into(),
                trigger_description: "Super+Shift+R".into(),
            })
            .unwrap(),
        command => panic!("expected a grab, got {command:?}"),
    }
    assert_eq!(within("BindShortcuts", task).await.unwrap().unwrap().0, 0);
    assert!(stored(&dirs).contains_key(OBS));

    let output = permissions(&dirs, &bus, &["revoke", OBS]).await;
    assert_eq!(output.status.code(), Some(0), "stderr:\n{}", stderr(&output));
    assert!(!stored(&dirs).contains_key(OBS));

    let (task, reply) = bind(&client, session, &mut portal.media).await;
    reply.send(ShortcutsDialogOutcome::Cancelled).unwrap();
    assert_eq!(
        within("BindShortcuts", task).await.unwrap().unwrap(),
        (1, Results::new())
    );
}

fn path(path: &str) -> OwnedObjectPath {
    OwnedObjectPath::try_from(path).unwrap()
}

fn handle(name: &str) -> OwnedObjectPath {
    path(&format!("/org/freedesktop/portal/desktop/request/1_42/{name}"))
}

async fn create_session(client: &Connection, session: &str) -> zbus::Result<(u32, Results)> {
    let body = (handle("create"), path(session), OBS, HashMap::<&str, Value>::new());
    call(client, PORTAL_PATH, shortcuts::INTERFACE, "CreateSession", &body).await
}

/// BindShortcuts of OBS's `record` shortcut on a task of its own, once the D-Bus side asked for
/// a dialog: the task, and where the dialog's answer goes. A grab the D-Bus side lets go of
/// first (the store was edited) is passed over.
async fn bind(
    client: &Connection,
    session: &str,
    media: &mut FakeMedia,
) -> (
    tokio::task::JoinHandle<zbus::Result<(u32, Results)>>,
    oneshot::Sender<ShortcutsDialogOutcome>,
) {
    static NEXT: AtomicU32 = AtomicU32::new(1);
    let number = NEXT.fetch_add(1, Ordering::Relaxed);
    let shortcuts = vec![(
        "record",
        HashMap::from([("description", Value::from("Start recording"))]),
    )];
    let body = (
        handle(&format!("bind{number}")),
        path(session),
        shortcuts,
        "",
        HashMap::<&str, Value>::new(),
    );
    let client = client.clone();
    let task =
        tokio::spawn(async move { call(&client, PORTAL_PATH, shortcuts::INTERFACE, "BindShortcuts", &body).await });
    loop {
        match media.command().await {
            MediaCommand::ShortcutsDialog { reply, .. } => return (task, reply),
            MediaCommand::UnregisterShortcut { key } => assert_eq!(&*key.shortcut_id, "record"),
            command => panic!("expected a shortcuts dialog, got {command:?}"),
        }
    }
}
