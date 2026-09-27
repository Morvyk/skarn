//! `xdg-desktop-portal-skarn permissions list|revoke`: what applications may do without asking
//! again, and taking it back.
//!
//! Two kinds of consent outlive a session. A screencast the user chose to have remembered
//! (`persist_mode` 2) is kept by the frontend, not by the portal: xdg-desktop-portal stores the
//! restore data Start returned in its permission store
//! (`org.freedesktop.impl.portal.PermissionStore`, table `screencast`) under a token it hands the
//! application, with that application as the one allowed to use it, and gives the data back to
//! SelectSources when the application presents the token. The table is the frontend's, shared
//! by the backends of every desktop the user runs, so an entry is this portal's only when its
//! data is (vendor `skarn`). Global shortcuts the user assigned are in the portal's own store
//! ([`store`]).
//!
//! `list` shows both, by application: what each remembered screencast shares, as its restore
//! data says ([`restore::decode`]): monitors by connector, windows by application, never a
//! window's title or a monitor's make, model or serial, which would end up in pasted terminal
//! output; and each shortcut with its trigger. `revoke` deletes an application's entries of this
//! portal from the permission store and its shortcuts from the store, so that its next Start
//! shows the picker and its next BindShortcuts the dialog. Entries of other portals are listed
//! but left alone. An entry the store fails to change is left and the others are revoked all the
//! same; one that went meanwhile is looked for again under its new token ([`revoke_screencasts`]).
//! Neither tool prints an entry's id, which is the token itself, even from the store's errors. A
//! portal that runs reads the shortcut store again at its next GlobalShortcuts call, and lets go
//! of the grabs of revoked shortcuts then. Choices remembered only while an application runs
//! (`persist_mode` 1) live in the frontend's memory and are neither listed nor revoked; they go
//! with the application.
//!
//! Every string printed came from an application or a file, and is printed with its control
//! characters escaped: a shortcut description must not send the terminal escape sequences.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::path::PathBuf;
use std::time::Duration;

use zbus::Connection;
use zbus::zvariant::{OwnedValue, Value};

use crate::Exit;
use crate::cli::PermissionsTool;
use crate::media::api::PersistedSource;
use crate::screencast::restore::{self, RestoreV1};
use crate::screencast::session::RestoreData;
use crate::shortcuts::store::{self, AppShortcuts, Store};

/// The permission store's table of remembered screencasts.
pub const TABLE: &str = "screencast";

/// How long a call to the permission store may take; the bus may have to start it first.
const PATIENCE: Duration = Duration::from_secs(10);

/// `org.freedesktop.impl.portal.PermissionStore`, the frontend's store of permissions
/// (xdg-permission-store, started by the bus when first called).
#[zbus::proxy(
    interface = "org.freedesktop.impl.portal.PermissionStore",
    default_service = "org.freedesktop.impl.portal.PermissionStore",
    default_path = "/org/freedesktop/impl/portal/PermissionStore"
)]
trait PermissionStore {
    /// The ids of the entries of `table`.
    fn list(&self, table: &str) -> zbus::Result<Vec<String>>;

    /// The entry `id` of `table`: the permissions each application has, and its data.
    fn lookup(&self, table: &str, id: &str) -> zbus::Result<(HashMap<String, Vec<String>>, OwnedValue)>;

    /// Removes the entry `id` of `table`.
    fn delete(&self, table: &str, id: &str) -> zbus::Result<()>;

    /// Removes what `app` may do with the entry `id` of `table`, leaving the other applications'.
    fn delete_permission(&self, table: &str, id: &str, app: &str) -> zbus::Result<()>;
}

/// A screencast the frontend remembers for an application.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Remembered {
    /// This portal's restore data.
    Screencast(RestoreV1),
    /// Restore data with this portal's name that it cannot read: damaged, or of another version.
    Unreadable,
    /// Another portal's restore data: `vendor` wrote it.
    Foreign { vendor: String },
}

/// One entry of the permission store's [`TABLE`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// The entry's id: the token the application restores with.
    pub id: String,
    /// The applications allowed to use it.
    pub apps: Vec<String>,
    pub remembered: Remembered,
}

impl Entry {
    /// Whether the entry is this portal's.
    fn ours(&self) -> bool {
        !matches!(self.remembered, Remembered::Foreign { .. })
    }
}

/// What the entry `id` with the permissions `permissions` and the data `data` remembers.
pub fn entry(id: &str, permissions: HashMap<String, Vec<String>>, data: OwnedValue) -> Entry {
    let mut apps: Vec<String> = permissions.into_keys().collect();
    apps.sort_unstable();
    Entry {
        id: id.to_owned(),
        apps,
        remembered: remembered(data),
    }
}

/// What restore data `data` remembers. The frontend stores the `(suv)` Start returned as the
/// entry's data; one more variant around it is taken off.
fn remembered(data: OwnedValue) -> Remembered {
    let value = match Value::from(data) {
        Value::Value(inner) => *inner,
        value => value,
    };
    let Ok((vendor, version, data)) = <(String, u32, OwnedValue)>::try_from(value) else {
        return Remembered::Foreign {
            vendor: "(no restore data)".into(),
        };
    };
    if vendor != restore::VENDOR {
        return Remembered::Foreign { vendor };
    }
    match restore::decode(&RestoreData { vendor, version, data }) {
        Some(restore) => Remembered::Screencast(restore),
        None => Remembered::Unreadable,
    }
}

/// Every entry of [`TABLE`] in the permission store on `bus`, in the store's order.
pub async fn screencasts(bus: &Connection) -> Result<Vec<Entry>, String> {
    let store = permission_store(bus).await?;
    let ids = patiently("list the remembered screencasts", None, store.list(TABLE))
        .await
        .map_err(|failed| failed.message)?;
    let mut entries = Vec::with_capacity(ids.len());
    for id in ids {
        let lookup = store.lookup(TABLE, &id);
        match patiently("read a remembered screencast", Some(&id), lookup).await {
            Ok((permissions, data)) => entries.push(entry(&id, permissions, data)),
            // Deleted meanwhile, by the frontend or another revoke.
            Err(failed) => tracing::debug!("skipping an entry of the {TABLE} table: {}", failed.message),
        }
    }
    Ok(entries)
}

/// What [`revoke_screencasts`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Revoked {
    /// How many remembered screencasts it forgot.
    pub forgotten: usize,
    /// Whether it failed to forget one, or to read the table again; the log says which.
    pub failed: bool,
}

/// How often [`revoke_screencasts`] reads the table: once, and again after entries that went
/// meanwhile, a bounded number of times.
const READINGS: usize = 3;

/// Forgets the screencasts of this portal the permission store on `bus` remembers for
/// `app_id`: an entry only it may use goes, from one it shares with others only its permission.
///
/// An entry the store fails to change is left, with an error in the log, and the others are
/// forgotten all the same. One that is gone when its turn comes was deleted meanwhile: by
/// another revoke, or by the frontend, which replaces an entry with a new one under a new token
/// each time the application restores it. So the table is then read again, and entries of the
/// application that were not there before are forgotten too. Fails only when the table cannot
/// be read at all.
pub async fn revoke_screencasts(bus: &Connection, app_id: &str) -> Result<Revoked, String> {
    let store = permission_store(bus).await?;
    let mut revoked = Revoked::default();
    let mut seen = HashSet::new();
    for reading in 0..READINGS {
        let entries = match screencasts(bus).await {
            Ok(entries) => entries,
            Err(err) if reading == 0 => return Err(err),
            Err(err) => {
                tracing::error!("{err}; entries added since it was first read are left");
                revoked.failed = true;
                break;
            }
        };
        let mut gone = false;
        for entry in entries {
            if !entry.ours() || !entry.apps.iter().any(|app| app == app_id) || !seen.insert(entry.id.clone()) {
                continue;
            }
            let what = "forget a remembered screencast";
            let forgot = if entry.apps.len() == 1 {
                patiently(what, Some(&entry.id), store.delete(TABLE, &entry.id)).await
            } else {
                let revoke = store.delete_permission(TABLE, &entry.id, app_id);
                patiently(what, Some(&entry.id), revoke).await
            };
            match forgot {
                Ok(()) => revoked.forgotten += 1,
                Err(failed) if failed.not_found => gone = true,
                Err(failed) => {
                    tracing::error!("{}; it is left", failed.message);
                    revoked.failed = true;
                }
            }
        }
        if !gone {
            break;
        }
    }
    Ok(revoked)
}

/// The proxy of the permission store on `bus`.
async fn permission_store(bus: &Connection) -> Result<PermissionStoreProxy<'static>, String> {
    PermissionStoreProxy::new(bus)
        .await
        .map_err(|err| format!("cannot reach the permission store: {err}"))
}

/// The error the permission store answers for an entry it does not have (`No entry for <id>`).
const NOT_FOUND: &str = "org.freedesktop.portal.Error.NotFound";

/// A call to the permission store that failed.
#[derive(Debug)]
struct Failed {
    /// Why, in words that hold no token.
    message: String,
    /// The store answered [`NOT_FOUND`].
    not_found: bool,
}

/// Awaits the call `call`, which is to `what`, for [`PATIENCE`] at most. `id`, the entry the
/// call names, is taken out of what the store answers: its messages name the entry, and an
/// entry's id is the token an application restores with, which is never printed.
async fn patiently<T>(what: &str, id: Option<&str>, call: impl Future<Output = zbus::Result<T>>) -> Result<T, Failed> {
    let err = match tokio::time::timeout(PATIENCE, call).await {
        Ok(Ok(value)) => return Ok(value),
        Ok(Err(err)) => err,
        Err(_) => {
            return Err(Failed {
                message: format!("cannot {what}: the permission store did not answer within {PATIENCE:?}"),
                not_found: false,
            });
        }
    };
    let not_found = matches!(&err, zbus::Error::MethodError(name, ..) if name.as_str() == NOT_FOUND);
    let mut said = err.to_string();
    if let Some(id) = id.filter(|id| !id.is_empty()) {
        said = said.replace(id, "(its token)");
    }
    Err(Failed {
        message: format!("cannot {what} in the permission store: {said}"),
        not_found,
    })
}

/// What one application may do without asking.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Allowed {
    /// The screencasts remembered for it, this portal's and others', in the store's order.
    pub screencasts: Vec<Remembered>,
    /// Its global shortcuts, by id.
    pub shortcuts: AppShortcuts,
}

/// What every application may do without asking, by application id; `app_id` limits it to one.
pub fn allowed(entries: &[Entry], shortcuts: &store::Assignments, app_id: Option<&str>) -> BTreeMap<String, Allowed> {
    let wanted = |app: &str| app_id.is_none_or(|app_id| app == app_id);
    let mut allowed: BTreeMap<String, Allowed> = BTreeMap::new();
    for entry in entries {
        for app in entry.apps.iter().filter(|app| wanted(app)) {
            let screencasts = &mut allowed.entry(app.clone()).or_default().screencasts;
            screencasts.push(entry.remembered.clone());
        }
    }
    for (app, assigned) in shortcuts.iter().filter(|(app, _)| wanted(app)) {
        allowed.entry(app.clone()).or_default().shortcuts = assigned.clone();
    }
    allowed
}

/// The text of `permissions list` for `allowed`; `app_id` is the application asked about, if
/// one was.
pub fn render_list(allowed: &BTreeMap<String, Allowed>, app_id: Option<&str>) -> String {
    if allowed.is_empty() {
        return match app_id {
            Some(app_id) => format!("{}: nothing is remembered\n", application(app_id)),
            None => "Nothing is remembered.\n".into(),
        };
    }
    let mut text = String::new();
    for (app, allowed) in allowed {
        let _ = writeln!(text, "{}", application(app));
        for remembered in &allowed.screencasts {
            let _ = match remembered {
                Remembered::Screencast(restore) => writeln!(text, "  screencast: {}", describe(restore)),
                Remembered::Unreadable => writeln!(text, "  screencast: restore data this portal cannot read"),
                Remembered::Foreign { vendor } => writeln!(
                    text,
                    "  screencast of another portal ({}), which revoke leaves alone",
                    printable(vendor)
                ),
            };
        }
        for (id, entry) in &allowed.shortcuts {
            let trigger = if entry.trigger.is_empty() {
                "unassigned".to_owned()
            } else if entry.trigger_description.is_empty() {
                format!("{} (not active)", printable(&entry.trigger))
            } else {
                printable(&entry.trigger_description)
            };
            let _ = writeln!(
                text,
                "  shortcut {}: {trigger} ({})",
                printable(id),
                printable(&entry.description)
            );
        }
    }
    text
}

/// What a remembered screencast shares, and since when: its sources by kind, monitors by
/// connector and windows by application, never by title or identity.
fn describe(restore: &RestoreV1) -> String {
    let sources: Vec<String> = restore
        .sources
        .iter()
        .map(|source| match &source.source {
            PersistedSource::Output { connector, .. } => format!("monitor {}", printable(connector)),
            PersistedSource::Window { app_id, .. } if app_id.is_empty() => "a window".into(),
            PersistedSource::Window { app_id, .. } => format!("a window of {}", printable(app_id)),
            PersistedSource::AllOutputs => "all monitors".into(),
        })
        .collect();
    let mut described = sources.join(", ");
    if restore.cursor.visible {
        described.push_str(", with the pointer");
    }
    if let Some(date) = date(restore.issued) {
        let _ = write!(described, " (remembered {date})");
    }
    described
}

/// How an application is named: its id, or what stands for the host applications, which have
/// none.
fn application(app_id: &str) -> String {
    if app_id.is_empty() {
        "\"\" (applications without an app id)".into()
    } else {
        printable(app_id)
    }
}

/// "1 screencast", "2 screencasts".
fn count(number: usize, noun: &str) -> String {
    if number == 1 {
        format!("1 {noun}")
    } else {
        format!("{number} {noun}s")
    }
}

/// `text` with its control characters escaped, as Rust escapes them (`\n`, `\u{1b}`).
fn printable(text: &str) -> String {
    text.chars()
        .flat_map(|c| {
            let escaped: Vec<char> = if c.is_control() {
                c.escape_default().collect()
            } else {
                vec![c]
            };
            escaped
        })
        .collect()
}

/// The UTC date of `seconds` since the Unix epoch, as `YYYY-MM-DD`; `None` for 0 (restore data
/// that did not say) or a date past the year 9999.
fn date(seconds: u64) -> Option<String> {
    if seconds == 0 {
        return None;
    }
    // Howard Hinnant's days-to-civil algorithm, for days since 1970-01-01.
    let days = i64::try_from(seconds / 86_400).ok()? + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days.rem_euclid(146_097);
    let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year <= 9999).then(|| format!("{year:04}-{month:02}-{day:02}"))
}

/// Runs a permissions tool: prints what `permissions list` lists, or forgets what `permissions
/// revoke` names and says what it forgot. Everything it can do is done even when a part fails
/// (the permission store is not installed, the shortcut store does not parse); the failures go
/// to stderr and make it exit 1.
pub fn run(tool: PermissionsTool) -> Exit {
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(err) => {
            tracing::error!("cannot start the D-Bus runtime: {err}");
            return Exit::Fatal;
        }
    };
    runtime.block_on(async move {
        let bus = crate::dbus::session_bus()
            .await
            .map_err(|err| format!("cannot connect to the session bus: {err}"));
        let file = store::default_file();
        match tool {
            PermissionsTool::List { app_id } => list(bus, file, app_id.as_deref()).await,
            PermissionsTool::Revoke { app_id } => revoke(bus, file, &app_id).await,
        }
    })
}

/// `permissions list [APP_ID]`.
async fn list(bus: Result<Connection, String>, file: Option<PathBuf>, app_id: Option<&str>) -> Exit {
    let mut exit = Exit::Normal;
    let entries = match bus {
        Ok(bus) => screencasts(&bus).await,
        Err(err) => Err(err),
    };
    let entries = entries.unwrap_or_else(|err| {
        tracing::error!("{err}; the remembered screencasts are not listed");
        exit = Exit::Fatal;
        Vec::new()
    });
    let mut store = Store::new(file);
    store.reload_if_changed();
    if store.failed() {
        exit = Exit::Fatal;
    }
    let allowed = allowed(&entries, store.assignments(), app_id);
    print!("{}", render_list(&allowed, app_id));
    exit
}

/// `permissions revoke APP_ID`.
async fn revoke(bus: Result<Connection, String>, file: Option<PathBuf>, app_id: &str) -> Exit {
    let mut exit = Exit::Normal;
    let revoked = match bus {
        Ok(bus) => revoke_screencasts(&bus, app_id).await,
        Err(err) => Err(err),
    };
    let screencasts = match revoked {
        Ok(revoked) => {
            if revoked.failed {
                exit = Exit::Fatal;
            }
            revoked.forgotten
        }
        Err(err) => {
            tracing::error!("{err}; the remembered screencasts of {} are left", application(app_id));
            exit = Exit::Fatal;
            0
        }
    };
    let mut store = Store::new(file);
    let mut shortcuts = 0;
    store.update(|assignments| {
        shortcuts = assignments.remove(app_id).map_or(0, |assigned| assigned.len());
        shortcuts > 0
    });
    if store.failed() {
        exit = Exit::Fatal;
    }
    let app = application(app_id);
    // Not when something could not be read or forgotten: it may be there still.
    if screencasts == 0 && shortcuts == 0 && exit == Exit::Normal {
        println!("{app}: nothing to forget");
    } else {
        println!(
            "{app}: forgot {} and {}",
            count(screencasts, "remembered screencast"),
            count(shortcuts, "global shortcut")
        );
    }
    if shortcuts > 0 {
        println!("A running portal lets go of the shortcuts at its next GlobalShortcuts call.");
    }
    exit
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::api::{CursorMode, SourceTypes};
    use crate::screencast::restore::{CursorChoice, RestoredSource};

    fn restore(sources: Vec<PersistedSource>) -> RestoreV1 {
        RestoreV1 {
            app_id: "com.obsproject.Studio".into(),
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
        }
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

    fn nautilus() -> PersistedSource {
        PersistedSource::Window {
            app_id: "org.gnome.Nautilus".into(),
            title: "Secret plans".into(),
            identifier: "f3a9".into(),
        }
    }

    fn owned(value: Value<'_>) -> OwnedValue {
        OwnedValue::try_from(value).unwrap()
    }

    #[test]
    fn restore_data_is_read_as_the_frontend_stores_it() {
        let data = restore(vec![dell(), nautilus()]);
        let encoded = restore::encode(&data).unwrap();
        let permissions = HashMap::from([("com.obsproject.Studio".to_owned(), vec!["yes".to_owned()])]);
        let read = entry("token", permissions.clone(), owned(encoded.try_clone().unwrap()));
        assert_eq!(read.apps, ["com.obsproject.Studio"]);
        assert_eq!(read.remembered, Remembered::Screencast(data.clone()));
        // Wrapped in one more variant.
        let wrapped = entry("token", permissions, owned(Value::Value(Box::new(encoded))));
        assert_eq!(wrapped.remembered, Remembered::Screencast(data));

        let foreign = owned(Value::from(("GNOME", 1u32, Value::from(7u32))));
        assert_eq!(remembered(foreign), Remembered::Foreign { vendor: "GNOME".into() });
        let unreadable = owned(Value::from((restore::VENDOR, restore::VERSION + 1, Value::from(7u32))));
        assert_eq!(remembered(unreadable), Remembered::Unreadable);
        assert!(matches!(
            remembered(owned(Value::from(7u32))),
            Remembered::Foreign { .. }
        ));
    }

    #[test]
    fn the_list_names_no_title_and_no_identity() {
        let entries = [
            Entry {
                id: "a".into(),
                apps: vec!["com.obsproject.Studio".into()],
                remembered: Remembered::Screencast(restore(vec![dell(), nautilus()])),
            },
            Entry {
                id: "b".into(),
                apps: vec!["com.obsproject.Studio".into(), "org.mozilla.firefox".into()],
                remembered: Remembered::Screencast(restore(vec![PersistedSource::AllOutputs])),
            },
            Entry {
                id: "c".into(),
                apps: vec!["com.obsproject.Studio".into()],
                remembered: Remembered::Foreign { vendor: "GNOME".into() },
            },
            Entry {
                id: "d".into(),
                apps: vec![String::new()],
                remembered: Remembered::Unreadable,
            },
        ];
        let mut shortcuts = store::Assignments::new();
        let obs = shortcuts.entry("com.obsproject.Studio".into()).or_default();
        let shortcut = |description: &str, trigger: &str, trigger_description: &str| store::Entry {
            description: description.into(),
            trigger: trigger.into(),
            trigger_description: trigger_description.into(),
        };
        obs.insert(
            "record".into(),
            shortcut("Record\u{1b}[2J", "Super+Shift+r", "Super+Shift+R"),
        );
        obs.insert("talk".into(), shortcut("Push to talk", "", ""));
        obs.insert("mute".into(), shortcut("Mute", "Ctrl+Alt+m", ""));

        let all = allowed(&entries, &shortcuts, None);
        assert_eq!(
            render_list(&all, None),
            "\"\" (applications without an app id)\n  \
             screencast: restore data this portal cannot read\n\
             com.obsproject.Studio\n  \
             screencast: monitor DP-1, a window of org.gnome.Nautilus (remembered 2026-09-21)\n  \
             screencast: all monitors (remembered 2026-09-21)\n  \
             screencast of another portal (GNOME), which revoke leaves alone\n  \
             shortcut mute: Ctrl+Alt+m (not active) (Mute)\n  \
             shortcut record: Super+Shift+R (Record\\u{1b}[2J)\n  \
             shortcut talk: unassigned (Push to talk)\n\
             org.mozilla.firefox\n  \
             screencast: all monitors (remembered 2026-09-21)\n"
        );
        let firefox = allowed(&entries, &shortcuts, Some("org.mozilla.firefox"));
        assert_eq!(firefox.keys().collect::<Vec<_>>(), ["org.mozilla.firefox"]);
        assert_eq!(
            render_list(
                &allowed(&entries, &shortcuts, Some("org.example.None")),
                Some("org.example.None")
            ),
            "org.example.None: nothing is remembered\n"
        );
        assert_eq!(render_list(&BTreeMap::new(), None), "Nothing is remembered.\n");
    }

    #[test]
    fn a_shared_pointer_is_said() {
        let mut data = restore(vec![nautilus()]);
        data.cursor.visible = true;
        data.issued = 0;
        assert_eq!(describe(&data), "a window of org.gnome.Nautilus, with the pointer");
    }

    #[test]
    fn dates_are_utc_days() {
        assert_eq!(date(0), None);
        assert_eq!(date(1).as_deref(), Some("1970-01-01"));
        assert_eq!(date(951_782_400).as_deref(), Some("2000-02-29"));
        assert_eq!(date(1_790_000_000).as_deref(), Some("2026-09-21"));
        assert_eq!(date(253_402_300_799).as_deref(), Some("9999-12-31"));
        assert_eq!(date(253_402_300_800), None);
        assert_eq!(date(u64::MAX), None);
    }

    #[test]
    fn control_characters_are_escaped() {
        assert_eq!(printable("plain ünïcödé"), "plain ünïcödé");
        assert_eq!(printable("a\u{1b}[31mb\nc\u{7f}"), "a\\u{1b}[31mb\\nc\\u{7f}");
    }
}
