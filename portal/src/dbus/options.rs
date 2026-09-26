//! The `a{sv}` options of the portal methods, and their `(response, results)` replies.
//!
//! Options are read leniently, as the other portal backends read them: an unknown key is
//! ignored, and so is a key of the wrong type or of an unreasonable size, with a warning, so that
//! one odd option does not fail a whole request. The frontend forwards only the keys it knows;
//! the size limits guard against callers that are not the frontend and against sizes nothing
//! legitimate sends.

use std::collections::HashMap;

use zbus::zvariant::{self, OwnedValue, Signature, Value};

/// The options of a portal method.
pub type Options = HashMap<String, OwnedValue>;

/// The results of a portal method.
pub type Results = HashMap<String, OwnedValue>;

/// The reply of a portal method: `(response, results)`.
pub type Reply = (u32, Results);

/// The longest string (and byte string: file names and paths) an option may hold, in bytes.
pub const MAX_STRING: usize = 4096;

/// The most entries an array or dictionary inside an option may hold.
pub const MAX_ENTRIES: usize = 256;

/// The longest `parent_window` argument the portal passes on, in bytes. The identifiers the
/// frontend forwards are a few dozen bytes long (`wayland:` and an xdg-foreign handle, `x11:` and
/// a window id in hex); a longer one is made up.
pub const MAX_PARENT_WINDOW: usize = 1024;

/// The `parent_window` argument of a method as the portal passes it on to Skarn: `value`, or ""
/// (no parent) with a warning when it is longer than [`MAX_PARENT_WINDOW`]. The frontend forwards
/// what the application sent unchanged, so an application chooses its length, and one too long
/// for Skarn's protocol would end the portal's connection.
pub fn parent_window(value: &str) -> &str {
    if value.len() > MAX_PARENT_WINDOW {
        tracing::warn!("ignoring a parent window of {} bytes", value.len());
        return "";
    }
    value
}

/// Reads option `key` as a `T`: `None` when it is missing, and also, with a warning, when it has
/// another type or holds a string or array over the limits. A value wrapped in a variant once
/// more is unwrapped.
///
/// `T` is anything zvariant converts a value to: `bool`, the integers, `String`,
/// `OwnedObjectPath`, `Vec`s, tuples for structures (`(String, Vec<(u32, String)>)` for a file
/// filter) and `HashMap`s.
pub fn get<T>(options: &Options, key: &str) -> Option<T>
where
    T: TryFrom<Value<'static>>,
    T::Error: Into<zvariant::Error>,
{
    let value = options.get(key)?;
    if let Some(excess) = oversized(value) {
        tracing::warn!("ignoring option {key:?}: it holds {excess}");
        return None;
    }
    // Only a value holding a file descriptor can fail to clone (when dup fails).
    let value = match value.try_clone() {
        Ok(value) => Value::from(value),
        Err(err) => {
            tracing::warn!("ignoring option {key:?}: {err}");
            return None;
        }
    };
    let signature = value.value_signature().to_string();
    match value.downcast::<T>() {
        Ok(value) => Some(value),
        Err(_) => {
            tracing::warn!("ignoring option {key:?}: it has the wrong type ({signature})");
            None
        }
    }
}

/// What in `value` exceeds the limits, if anything.
fn oversized(value: &Value<'_>) -> Option<String> {
    match value {
        Value::Str(string) if string.len() > MAX_STRING => Some(format!("a string of {} bytes", string.len())),
        Value::ObjectPath(path) if path.len() > MAX_STRING => Some(format!("a path of {} bytes", path.len())),
        Value::Value(inner) => oversized(inner),
        Value::Array(array) => {
            // Byte arrays hold file names and paths: they are limited like strings.
            let (limit, what) = if *array.element_signature() == Signature::U8 {
                (MAX_STRING, "bytes")
            } else {
                (MAX_ENTRIES, "entries")
            };
            if array.len() > limit {
                return Some(format!("an array of {} {what}", array.len()));
            }
            array.inner().iter().find_map(oversized)
        }
        Value::Dict(dict) => {
            let entries = dict.iter().count();
            if entries > MAX_ENTRIES {
                return Some(format!("a dictionary of {entries} entries"));
            }
            dict.iter()
                .find_map(|(key, value)| oversized(key).or_else(|| oversized(value)))
        }
        Value::Structure(structure) => structure.fields().iter().find_map(oversized),
        _ => None,
    }
}

/// The response codes of the portal methods.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Response {
    /// The request succeeded.
    Success = 0,
    /// The user cancelled it, or the request was closed.
    Cancelled = 1,
    /// It ended another way: an error, a missing feature, a window that went away.
    Other = 2,
}

impl Response {
    /// The reply with this response and no results.
    pub fn reply(self) -> Reply {
        (self as u32, Results::new())
    }
}

/// A successful reply with `results`.
pub fn success(results: Results) -> Reply {
    (Response::Success as u32, results)
}

/// Adds `key` to `results`.
pub fn insert<'v>(results: &mut Results, key: &str, value: impl Into<Value<'v>>) {
    // Only a value holding a file descriptor can fail (when dup fails); results carry none.
    match OwnedValue::try_from(value.into()) {
        Ok(value) => {
            results.insert(key.to_owned(), value);
        }
        Err(err) => tracing::warn!("dropping result {key:?}: {err}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::zvariant::{OwnedObjectPath, StructureBuilder};

    fn vardict(entries: Vec<(&str, Value<'static>)>) -> Options {
        entries
            .into_iter()
            .map(|(key, value)| (key.to_owned(), OwnedValue::try_from(value).unwrap()))
            .collect()
    }

    #[test]
    fn basic_types() {
        let options = vardict(vec![
            ("multiple", Value::from(true)),
            ("types", Value::from(3u32)),
            ("title", Value::from("Share")),
            ("path", Value::from(OwnedObjectPath::try_from("/a/b").unwrap())),
            ("nested", Value::Value(Box::new(Value::from(7u32)))),
        ]);
        assert_eq!(get::<bool>(&options, "multiple"), Some(true));
        assert_eq!(get::<u32>(&options, "types"), Some(3));
        assert_eq!(get::<String>(&options, "title").as_deref(), Some("Share"));
        assert_eq!(
            get::<OwnedObjectPath>(&options, "path")
                .as_deref()
                .map(|path| path.as_str()),
            Some("/a/b")
        );
        assert_eq!(get::<u32>(&options, "nested"), Some(7), "a variant in a variant");
        assert_eq!(get::<u32>(&options, "missing"), None);
    }

    #[test]
    fn a_wrong_type_is_ignored() {
        let options = vardict(vec![("types", Value::from("3")), ("multiple", Value::from(1u32))]);
        assert_eq!(get::<u32>(&options, "types"), None);
        assert_eq!(get::<bool>(&options, "multiple"), None);
        assert_eq!(get::<String>(&options, "types").as_deref(), Some("3"));
        // Integers are not widened or narrowed either.
        assert_eq!(get::<u64>(&options, "multiple"), None);
    }

    #[test]
    fn containers() {
        // A FileChooser filter list, a(sa(us)).
        let filters = vec![(
            "Images".to_owned(),
            vec![(0u32, "*.png".to_owned()), (1, "image/jpeg".to_owned())],
        )];
        let filter = StructureBuilder::new()
            .add_field("Text")
            .append_field(Value::from(vec![(0u32, "*.txt")]))
            .build()
            .unwrap();
        let options = vardict(vec![
            ("filters", Value::from(filters.clone())),
            ("current_filter", Value::from(filter)),
            ("current_folder", Value::from(b"/home/u\0".to_vec())),
            ("vardict", Value::from(HashMap::from([("k", Value::from(1u32))]))),
        ]);
        assert_eq!(
            get::<Vec<(String, Vec<(u32, String)>)>>(&options, "filters"),
            Some(filters)
        );
        assert_eq!(
            get::<(String, Vec<(u32, String)>)>(&options, "current_filter"),
            Some(("Text".to_owned(), vec![(0, "*.txt".to_owned())]))
        );
        assert_eq!(get::<Vec<u8>>(&options, "current_folder"), Some(b"/home/u\0".to_vec()));
        let dict = get::<HashMap<String, OwnedValue>>(&options, "vardict").unwrap();
        assert_eq!(u32::try_from(&dict["k"]), Ok(1));
        // The wrong structure is the wrong type.
        assert_eq!(get::<(String, u32)>(&options, "current_filter"), None);
    }

    #[test]
    fn oversized_values_are_ignored() {
        let long = "x".repeat(MAX_STRING + 1);
        let path = vec![b'/'; MAX_STRING + 1];
        let many: Vec<u32> = (0..MAX_ENTRIES as u32 + 1).collect();
        let nested = vec![(0u32, long.clone())];
        let options = vardict(vec![
            ("longest", Value::from("x".repeat(MAX_STRING))),
            ("long", Value::from(long.clone())),
            ("path", Value::from(path)),
            ("fine path", Value::from(vec![b'/'; MAX_STRING])),
            ("many", Value::from(many)),
            ("nested", Value::from(nested)),
            ("in a variant", Value::Value(Box::new(Value::from(long.clone())))),
        ]);
        assert_eq!(get::<String>(&options, "longest").map(|s| s.len()), Some(MAX_STRING));
        assert_eq!(get::<String>(&options, "long"), None);
        assert_eq!(get::<Vec<u8>>(&options, "path"), None);
        assert_eq!(get::<Vec<u8>>(&options, "fine path").map(|p| p.len()), Some(MAX_STRING));
        assert_eq!(get::<Vec<u32>>(&options, "many"), None);
        assert_eq!(get::<Vec<(u32, String)>>(&options, "nested"), None);
        assert_eq!(get::<String>(&options, "in a variant"), None);

        let entries: HashMap<String, u32> = (0..MAX_ENTRIES as u32 + 1).map(|n| (n.to_string(), n)).collect();
        let options = vardict(vec![("dict", Value::from(entries))]);
        assert_eq!(get::<HashMap<String, u32>>(&options, "dict"), None);
    }

    #[test]
    fn a_parent_window_too_long_to_be_one_is_dropped() {
        assert_eq!(
            parent_window("wayland:Rj9sWb5cQ2zhH3X1k0aB8dLmNpQrStUv"),
            "wayland:Rj9sWb5cQ2zhH3X1k0aB8dLmNpQrStUv"
        );
        assert_eq!(parent_window(""), "");
        let longest = "x".repeat(MAX_PARENT_WINDOW);
        assert_eq!(parent_window(&longest), longest);
        assert_eq!(parent_window(&format!("wayland:{}", "a".repeat(4072))), "");
    }

    #[test]
    fn replies() {
        assert_eq!(Response::Cancelled.reply(), (1, Results::new()));
        assert_eq!(Response::Other.reply().0, 2);
        let mut results = Results::new();
        insert(&mut results, "session_id", "s1");
        insert(&mut results, "persist_mode", 0u32);
        let (response, results) = success(results);
        assert_eq!(response, 0);
        assert_eq!(<&str>::try_from(&results["session_id"]), Ok("s1"));
        assert_eq!(u32::try_from(&results["persist_mode"]), Ok(0));
    }
}
