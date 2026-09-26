//! Restore data: how a ScreenCast choice is remembered (`restore_data`).
//!
//! The frontend keeps what Start returns as `restore_data` under a token it gives the
//! application (in its permission store for `persist_mode` 2, in memory while the application
//! runs for 1), and hands the data to SelectSources when the application presents the token
//! again, forgetting its copy: each Start that is to be remembered returns data anew. The data
//! is `(suv)`: this portal's name, the version of its format, and an `a{sv}`:
//!
//! ```text
//! "app_id"          s       the application it was issued to ("" for a host application)
//! "types"           u       the source types the application asked for (MONITOR 1, WINDOW 2)
//! "cursor_visible"  b       the picker's Show cursor switch as the user left it
//! "cursor_mode"     u       the cursor mode the application had asked for then, which set where
//!                           the switch started
//! "sources"         aa{sv}  1 to 16 entries, in stream order, each with
//!     "kind"        s       "output", "window" or "workspace" (all outputs; "all-outputs" is
//!                           read as well)
//!     "id"          s       the stream's id, which the restored stream keeps
//!     output:  "connector" s, "make" s, "model" s, "serial" s    (Skarn's output identity)
//!              "unique" b    no other output had that identity then (optional)
//!     window:  "app_id" s, "title" s, "identifier" s
//! "issued"          t       when, in seconds since the Unix epoch (for people reading the store)
//! ```
//!
//! A dictionary, so that a later version of the portal can add keys without a new format: keys
//! it does not know are ignored. The version changes only when a key changes its meaning.
//! Decoding is strict and bounded, since the data may be another portal's, an older one's, or
//! damaged: another vendor or version, no sources or more than 16, a string over
//! [`MAX_STRING`] bytes, an unknown kind, two sources with one id, or a key missing or of the
//! wrong type make it unusable, and the user is asked as if there were none, as the ScreenCast
//! documentation wants for data that cannot be restored. Only "unique" may be missing: data
//! issued before it was added lacks it, and is read as not unique, which finds the monitor on
//! its connector only (`restore_match.rs`) and else asks. Nothing of the data reaches the log:
//! it names the user's monitors and windows. Window titles longer than that are kept clipped
//! (`restore_match.rs` compares them clipped).

use std::collections::{HashMap, HashSet};

use zbus::zvariant::{self, OwnedValue, Type, Value};

use super::session::RestoreData;
use crate::media::api::{CursorMode, PersistedSource, SourceTypes};
pub use crate::media::restore_match::MAX_STRING;
use crate::media::restore_match::clip;

/// Who wrote the data: this portal.
pub const VENDOR: &str = "skarn";

/// The version of the format this portal writes and reads.
pub const VERSION: u32 = 1;

/// The most sources restore data holds (as many as Skarn's picker preselects).
pub const MAX_SOURCES: usize = 16;

/// The picker's Show cursor switch as the user left it, and the cursor mode the application had
/// asked for then, which decided where the switch started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CursorChoice {
    pub visible: bool,
    pub asked: CursorMode,
}

impl CursorChoice {
    /// Where the switch starts for an application that asks for `asked`: on unless it asked for
    /// the cursor hidden.
    pub fn starts_visible(asked: CursorMode) -> bool {
        asked != CursorMode::Hidden
    }

    /// The switch for a restore, now that the application asks for `asked`: where the user put
    /// it if they turned it away from where it started, and else where it would start now. A
    /// user who overruled the application is heard again, and an application that shows or
    /// hides the cursor at its own user's word (OBS's Show cursor) is followed.
    pub fn visible_for(self, asked: CursorMode) -> bool {
        if self.visible == Self::starts_visible(self.asked) {
            Self::starts_visible(asked)
        } else {
            self.visible
        }
    }
}

/// The kind all outputs are written with: the name they had until S1 made "workspace" mean a
/// virtual desktop. Tokens in the permission store carry it, and an older portal reads only it,
/// so this one keeps writing it.
const ALL_OUTPUTS_KIND: &str = "workspace";

/// The kind's name since S1, which is read as well.
const ALL_OUTPUTS_KIND_S1: &str = "all-outputs";

/// One remembered source, with the id of its stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestoredSource {
    pub id: String,
    pub source: PersistedSource,
}

/// Restore data of version 1.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestoreV1 {
    /// The application it was issued to.
    pub app_id: String,
    /// The source types that application asked for.
    pub types: SourceTypes,
    pub cursor: CursorChoice,
    /// 1 to [`MAX_SOURCES`], in stream order.
    pub sources: Vec<RestoredSource>,
    /// Seconds since the Unix epoch.
    pub issued: u64,
}

/// `restore` as restore data, `(suv)`, with its strings clipped to [`MAX_STRING`] bytes; `None`
/// when it has no sources or more than [`MAX_SOURCES`], which no restore could read back.
pub fn encode(restore: &RestoreV1) -> Option<Value<'static>> {
    if restore.sources.is_empty() || restore.sources.len() > MAX_SOURCES {
        return None;
    }
    let string = |value: &str| Value::from(clip(value).to_owned());
    let sources: Vec<HashMap<&str, Value<'static>>> = restore
        .sources
        .iter()
        .map(|RestoredSource { id, source }| {
            let mut entry = HashMap::from([("id", string(id))]);
            let (kind, fields) = match source {
                PersistedSource::Output {
                    connector,
                    make,
                    model,
                    serial,
                    unique,
                } => {
                    entry.insert("unique", Value::from(*unique));
                    (
                        "output",
                        vec![
                            ("connector", connector),
                            ("make", make),
                            ("model", model),
                            ("serial", serial),
                        ],
                    )
                }
                PersistedSource::Window {
                    app_id,
                    title,
                    identifier,
                } => (
                    "window",
                    vec![("app_id", app_id), ("title", title), ("identifier", identifier)],
                ),
                PersistedSource::AllOutputs => (ALL_OUTPUTS_KIND, Vec::new()),
            };
            entry.insert("kind", Value::from(kind));
            for (key, value) in fields {
                entry.insert(key, string(value));
            }
            entry
        })
        .collect();
    let data = HashMap::from([
        ("app_id", string(&restore.app_id)),
        ("types", Value::from(restore.types.bits())),
        ("cursor_visible", Value::from(restore.cursor.visible)),
        ("cursor_mode", Value::from(restore.cursor.asked as u32)),
        ("sources", Value::from(sources)),
        ("issued", Value::from(restore.issued)),
    ]);
    Some(Value::from((VENDOR, VERSION, Value::from(data))))
}

/// The restore data an application handed SelectSources, if it is this portal's and can be
/// read (see the module documentation); `None` asks the user as without.
pub fn decode(data: &RestoreData) -> Option<RestoreV1> {
    if data.vendor != VENDOR || data.version != VERSION {
        tracing::debug!(
            vendor = data.vendor,
            version = data.version,
            "restore data of another portal or version: asking the user"
        );
        return None;
    }
    match read(&data.data) {
        Ok(restore) => Some(restore),
        Err(why) => {
            tracing::debug!("unusable restore data ({why}): asking the user");
            None
        }
    }
}

/// Reads the `a{sv}` of version 1. The error names what is wrong, and no string of the data.
fn read(data: &OwnedValue) -> Result<RestoreV1, String> {
    let data = Fields::of(data)?;
    let types = data.get::<u32>("types")?;
    let types = SourceTypes::from_bits(types)
        .filter(|types| !types.is_empty())
        .ok_or_else(|| format!("\"types\" is no source type ({types})"))?;
    let asked = match data.get::<u32>("cursor_mode")? {
        1 => CursorMode::Hidden,
        2 => CursorMode::Embedded,
        4 => CursorMode::Metadata,
        mode => return Err(format!("\"cursor_mode\" is no cursor mode ({mode})")),
    };
    let entries = data.get::<Vec<HashMap<String, OwnedValue>>>("sources")?;
    if entries.is_empty() || entries.len() > MAX_SOURCES {
        return Err(format!("{} sources", entries.len()));
    }
    let sources = entries
        .into_iter()
        .map(|entry| source(&Fields(entry)))
        .collect::<Result<Vec<_>, _>>()?;
    let mut ids = HashSet::new();
    if !sources.iter().all(|source| ids.insert(&source.id)) {
        return Err("two sources have one id".into());
    }
    Ok(RestoreV1 {
        app_id: data.string("app_id")?,
        types,
        cursor: CursorChoice {
            visible: data.get("cursor_visible")?,
            asked,
        },
        sources,
        issued: data.get("issued")?,
    })
}

/// Reads one entry of `sources`.
fn source(entry: &Fields) -> Result<RestoredSource, String> {
    let source = match entry.string("kind")?.as_str() {
        "output" => PersistedSource::Output {
            connector: entry.string("connector")?,
            make: entry.string("make")?,
            model: entry.string("model")?,
            serial: entry.string("serial")?,
            unique: entry.optional("unique")?.unwrap_or(false),
        },
        "window" => PersistedSource::Window {
            app_id: entry.string("app_id")?,
            title: entry.string("title")?,
            identifier: entry.string("identifier")?,
        },
        ALL_OUTPUTS_KIND | ALL_OUTPUTS_KIND_S1 => PersistedSource::AllOutputs,
        _ => return Err("a source of an unknown kind".into()),
    };
    Ok(RestoredSource {
        id: entry.string("id")?,
        source,
    })
}

/// A dictionary of restore data, read strictly.
struct Fields(HashMap<String, OwnedValue>);

impl Fields {
    /// `value`, which must be an `a{sv}`.
    fn of(value: &OwnedValue) -> Result<Fields, String> {
        exactly(value, "the data").map(Fields)
    }

    /// Key `key`, which must hold a `T`.
    fn get<T>(&self, key: &str) -> Result<T, String>
    where
        T: TryFrom<Value<'static>> + Type,
        T::Error: Into<zvariant::Error>,
    {
        self.optional(key)?.ok_or_else(|| format!("no {key:?}"))
    }

    /// Key `key`, which must hold a `T` if it is there.
    fn optional<T>(&self, key: &str) -> Result<Option<T>, String>
    where
        T: TryFrom<Value<'static>> + Type,
        T::Error: Into<zvariant::Error>,
    {
        self.0
            .get(key)
            .map(|value| exactly(value, &format!("{key:?}")))
            .transpose()
    }

    /// Key `key`, which must hold a string of at most [`MAX_STRING`] bytes.
    fn string(&self, key: &str) -> Result<String, String> {
        let string: String = self.get(key)?;
        if string.len() > MAX_STRING {
            return Err(format!("{key:?} holds {} bytes", string.len()));
        }
        Ok(string)
    }
}

/// `value` as a `T`, of exactly its D-Bus type (a variant holding it once more is unwrapped, as
/// options are); `what` names it in the error.
fn exactly<T>(value: &OwnedValue, what: &str) -> Result<T, String>
where
    T: TryFrom<Value<'static>> + Type,
    T::Error: Into<zvariant::Error>,
{
    let value = match Value::from(value.try_clone().map_err(|err| err.to_string())?) {
        Value::Value(inner) => *inner,
        value => value,
    };
    let wrong = format!("{what} has the wrong type ({})", value.value_signature());
    if value.value_signature() != T::SIGNATURE {
        return Err(wrong);
    }
    value.downcast().map_err(|_| wrong)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dbus::options::Options;
    use crate::media::api::Capabilities;
    use crate::screencast::session::SelectOpts;

    fn restore() -> RestoreV1 {
        RestoreV1 {
            app_id: "com.obsproject.Studio".into(),
            types: SourceTypes::MONITOR | SourceTypes::WINDOW,
            cursor: CursorChoice {
                visible: false,
                asked: CursorMode::Embedded,
            },
            sources: vec![
                RestoredSource {
                    id: "0".into(),
                    source: PersistedSource::Output {
                        connector: "DP-1".into(),
                        make: "DEL".into(),
                        model: "DELL U2723QE".into(),
                        serial: "7XK2F83".into(),
                        unique: true,
                    },
                },
                RestoredSource {
                    id: "1".into(),
                    source: PersistedSource::Window {
                        app_id: "org.gnome.Nautilus".into(),
                        title: "Home".into(),
                        identifier: "f3a9c0de5b7a4e1f".into(),
                    },
                },
                RestoredSource {
                    id: "2".into(),
                    source: PersistedSource::AllOutputs,
                },
            ],
            issued: 1_790_000_000,
        }
    }

    /// `value` as SelectSources hands restore data on: through its options.
    fn handed_back(value: Value<'static>) -> Option<RestoreData> {
        let options: Options = HashMap::from([("restore_data".to_owned(), OwnedValue::try_from(value).unwrap())]);
        SelectOpts::parse(&options, &Capabilities::default()).restore_data
    }

    /// A version 1 `(suv)` with `data` as its dictionary.
    fn version_1(data: HashMap<&'static str, Value<'static>>) -> Option<RestoreV1> {
        decode(&handed_back(Value::from((VENDOR, VERSION, Value::from(data))))?)
    }

    /// The first source of [`restore`], the Dell monitor, as [`encode`] writes it but for
    /// "unique", which data issued before it was added lacks.
    fn dell_entry() -> HashMap<&'static str, Value<'static>> {
        [
            ("kind", "output"),
            ("id", "0"),
            ("connector", "DP-1"),
            ("make", "DEL"),
            ("model", "DELL U2723QE"),
            ("serial", "7XK2F83"),
        ]
        .into_iter()
        .map(|(key, value)| (key, Value::from(value.to_owned())))
        .collect()
    }

    /// The dictionary of [`restore`] as [`encode`] writes it, to take apart.
    fn dictionary() -> HashMap<&'static str, Value<'static>> {
        let restore = restore();
        let mut dell = dell_entry();
        dell.insert("unique", Value::from(true));
        HashMap::from([
            ("app_id", Value::from(restore.app_id)),
            ("types", Value::from(3u32)),
            ("cursor_visible", Value::from(false)),
            ("cursor_mode", Value::from(2u32)),
            ("sources", Value::from(vec![dell])),
            ("issued", Value::from(1_790_000_000u64)),
        ])
    }

    #[test]
    fn restore_data_goes_round() {
        let restore = restore();
        let value = encode(&restore).unwrap();
        // The frontend keeps only data of this signature.
        assert_eq!(value.value_signature(), "(suv)");
        let handed = handed_back(value).unwrap();
        assert_eq!((handed.vendor.as_str(), handed.version), (VENDOR, VERSION));
        assert_eq!(decode(&handed), Some(restore));
    }

    #[test]
    fn the_dictionary_is_read_as_written() {
        let decoded = version_1(dictionary()).unwrap();
        assert_eq!(decoded.app_id, "com.obsproject.Studio");
        assert_eq!(decoded.sources, restore().sources[..1]);
        // Keys a later portal adds are ignored.
        let mut later = dictionary();
        later.insert("frame_rate", Value::from(60u32));
        assert_eq!(version_1(later), Some(decoded));
    }

    /// Data issued before "unique" was added describes each monitor as a twin, found on its
    /// connector only; a "unique" of another type is damage, and the data is not read.
    #[test]
    fn an_output_that_does_not_say_whether_it_was_unique_is_a_twin() {
        let unique = |unique: Option<Value<'static>>| -> Option<bool> {
            let mut dell = dell_entry();
            dell.extend(unique.map(|unique| ("unique", unique)));
            let mut data = dictionary();
            data.insert("sources", Value::from(vec![dell]));
            match version_1(data)?.sources[0].source {
                PersistedSource::Output { unique, .. } => Some(unique),
                ref source => panic!("an output expected: {source:?}"),
            }
        };
        assert_eq!(unique(Some(Value::from(true))), Some(true));
        assert_eq!(unique(Some(Value::from(false))), Some(false));
        assert_eq!(unique(None), Some(false), "issued before the key");
        assert_eq!(unique(Some(Value::from("true"))), None);
        assert_eq!(unique(Some(Value::from(1u32))), None);
        // A twin goes round as one.
        let mut twin = restore();
        let PersistedSource::Output { unique, .. } = &mut twin.sources[0].source else {
            panic!("an output expected");
        };
        *unique = false;
        assert_eq!(decode(&handed_back(encode(&twin).unwrap()).unwrap()), Some(twin));
    }

    #[test]
    fn another_vendor_or_version_is_not_read() {
        let data = || Value::from(dictionary());
        let foreign = handed_back(Value::from(("GNOME", 1u32, data()))).unwrap();
        assert_eq!(decode(&foreign), None);
        let newer = handed_back(Value::from((VENDOR, 2u32, data()))).unwrap();
        assert_eq!(decode(&newer), None);
        let older = handed_back(Value::from((VENDOR, 0u32, data()))).unwrap();
        assert_eq!(decode(&older), None);
        // Not even a dictionary, or one of strings only.
        let broken = handed_back(Value::from((VENDOR, VERSION, Value::from("DP-1")))).unwrap();
        assert_eq!(decode(&broken), None);
        let strings = Value::from(HashMap::from([("app_id", "com.obsproject.Studio")]));
        let strings = handed_back(Value::from((VENDOR, VERSION, strings))).unwrap();
        assert_eq!(decode(&strings), None);
    }

    #[test]
    fn oversized_data_is_not_read() {
        let id = |id: String| -> Value<'static> {
            let entry: HashMap<&str, Value<'static>> =
                HashMap::from([("kind", Value::from("workspace")), ("id", Value::from(id))]);
            Value::from(vec![entry])
        };
        let mut longest = dictionary();
        longest.insert("sources", id("x".repeat(MAX_STRING)));
        assert!(version_1(longest).is_some(), "a string at the limit");
        let mut long = dictionary();
        long.insert("sources", id("x".repeat(MAX_STRING + 1)));
        assert_eq!(version_1(long), None, "a string over the limit");
        let mut long_app = dictionary();
        long_app.insert("app_id", Value::from("x".repeat(MAX_STRING + 1)));
        assert_eq!(version_1(long_app), None);

        let all_outputs = |count: usize| -> Value<'static> {
            let entries: Vec<HashMap<&str, Value<'static>>> = (0..count)
                .map(|id| HashMap::from([("kind", Value::from("workspace")), ("id", Value::from(id.to_string()))]))
                .collect();
            Value::from(entries)
        };
        let mut most = dictionary();
        most.insert("sources", all_outputs(MAX_SOURCES));
        assert_eq!(version_1(most).map(|restore| restore.sources.len()), Some(MAX_SOURCES));
        let mut too_many = dictionary();
        too_many.insert("sources", all_outputs(MAX_SOURCES + 1));
        assert_eq!(version_1(too_many), None);
        let mut none = dictionary();
        none.insert("sources", all_outputs(0));
        assert_eq!(version_1(none), None);
    }

    #[test]
    fn missing_keys_and_wrong_types_are_not_read() {
        for key in ["app_id", "types", "cursor_visible", "cursor_mode", "sources", "issued"] {
            let mut data = dictionary();
            data.remove(key);
            assert_eq!(version_1(data), None, "without {key:?}");
        }
        for (key, value) in [
            ("app_id", Value::from(7u32)),
            ("types", Value::from("3")),
            ("types", Value::from(3u64)),
            // VIRTUAL, and nothing.
            ("types", Value::from(4u32)),
            ("types", Value::from(0u32)),
            ("cursor_visible", Value::from(1u32)),
            ("cursor_mode", Value::from(3u32)),
            ("sources", Value::from("DP-1")),
            ("issued", Value::from(7u32)),
        ] {
            let mut data = dictionary();
            data.insert(key, value);
            assert_eq!(version_1(data), None, "{key:?} of the wrong type");
        }
        // A source without a key of its kind, of an unknown kind, or with the wrong type.
        let output = |drop: &str, kind: &str| -> Value<'static> {
            let mut entry: HashMap<&str, Value<'static>> = [
                ("kind", kind),
                ("id", "0"),
                ("connector", "DP-1"),
                ("make", "DEL"),
                ("model", "DELL U2723QE"),
                ("serial", ""),
            ]
            .into_iter()
            .map(|(key, value)| (key, Value::from(value.to_owned())))
            .collect();
            entry.remove(drop);
            Value::from(vec![entry])
        };
        for (drop, kind) in [("serial", "output"), ("id", "output"), ("", "monitor"), ("", "window")] {
            let mut data = dictionary();
            data.insert("sources", output(drop, kind));
            assert_eq!(version_1(data), None, "{kind} without {drop:?}");
        }
        let mut data = dictionary();
        data.insert("sources", output("", "output"));
        assert!(version_1(data).is_some(), "an output with every key");
        let mut numbered = dictionary();
        let entry: HashMap<&str, Value<'static>> =
            HashMap::from([("kind", Value::from("workspace")), ("id", Value::from(0u32))]);
        numbered.insert("sources", Value::from(vec![entry]));
        assert_eq!(version_1(numbered), None, "an id that is no string");
        // Sources are dictionaries, not variants holding them.
        let mut variants = dictionary();
        let entry: HashMap<&str, Value<'static>> =
            HashMap::from([("kind", Value::from("workspace")), ("id", Value::from("0"))]);
        variants.insert("sources", Value::from(vec![Value::from(entry)]));
        assert_eq!(version_1(variants), None, "sources of the wrong type");
    }

    /// All outputs are read under their old kind and their new one, and written under the old
    /// one, which older portals and the tokens already in the permission store use.
    #[test]
    fn all_outputs_are_read_under_both_kinds_and_written_under_the_old_one() {
        for kind in ["workspace", "all-outputs"] {
            let entry: HashMap<&str, Value<'static>> =
                HashMap::from([("kind", Value::from(kind)), ("id", Value::from("0"))]);
            let mut data = dictionary();
            data.insert("sources", Value::from(vec![entry]));
            let restore = version_1(data).unwrap_or_else(|| panic!("{kind:?} is not read"));
            assert_eq!(restore.sources[0].source, PersistedSource::AllOutputs, "{kind:?}");
        }
        let written = format!("{:?}", encode(&restore()).unwrap());
        assert!(written.contains("\"workspace\""), "{written}");
        assert!(!written.contains("all-outputs"), "{written}");
    }

    #[test]
    fn two_sources_with_one_id_are_not_read() {
        let mut restore = restore();
        restore.sources[1].id = "0".into();
        assert_eq!(decode(&handed_back(encode(&restore).unwrap()).unwrap()), None);
    }

    #[test]
    fn long_titles_are_kept_clipped() {
        let mut restore = restore();
        let long = "é".repeat(MAX_STRING);
        restore.sources[1].source = PersistedSource::Window {
            app_id: "org.example.Editor".into(),
            title: long.clone(),
            identifier: "f3a9".into(),
        };
        let decoded = decode(&handed_back(encode(&restore).unwrap()).unwrap()).unwrap();
        let PersistedSource::Window { title, .. } = &decoded.sources[1].source else {
            panic!("a window expected: {decoded:?}");
        };
        assert_eq!(title.len(), MAX_STRING);
        assert!(long.starts_with(title.as_str()));
    }

    #[test]
    fn nothing_or_too_much_is_not_encoded() {
        let mut restore = restore();
        let source = restore.sources[2].clone();
        restore.sources = (0..=MAX_SOURCES)
            .map(|id| RestoredSource {
                id: id.to_string(),
                ..source.clone()
            })
            .collect();
        assert_eq!(encode(&restore), None);
        restore.sources.clear();
        assert_eq!(encode(&restore), None);
    }

    #[test]
    fn the_cursor_switch_follows_the_application_unless_the_user_overruled_it() {
        use CursorMode::{Embedded, Hidden, Metadata};
        let left = |visible, asked| CursorChoice { visible, asked };
        // Left where it started: the application decides now.
        for (then, now, visible) in [
            (left(true, Embedded), Hidden, false),
            (left(true, Embedded), Metadata, true),
            (left(false, Hidden), Embedded, true),
            (left(false, Hidden), Hidden, false),
        ] {
            assert_eq!(then.visible_for(now), visible, "{then:?} → {now:?}");
        }
        // Turned: the user decides.
        for now in [Hidden, Embedded, Metadata] {
            assert!(!left(false, Embedded).visible_for(now));
            assert!(left(true, Hidden).visible_for(now));
        }
    }
}
