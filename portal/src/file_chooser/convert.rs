//! The mapping between a FileChooser call and the chooser's JSON (contract §4.4).
//!
//! A call becomes an [`ipc::Request`] mechanically: every option the method takes keeps its
//! D-Bus name and type, `ay` paths become [`FsPath`]s without their trailing NUL, and the portal
//! adds the call's handle, application id, parent window and title. Options the method does not
//! take are left out, so the chooser never sees `files` in an OpenFile or `multiple` in a
//! SaveFile; options of the wrong type or of an unreasonable size are left out with a warning,
//! as every portal method reads its options ([`options::get`]).
//!
//! The chooser's [`ipc::Response`] is not trusted as it comes: it is the answer of another
//! process, whose URIs go to an application that will open or write those files. Before the
//! reply the portal checks every result against what it asked:
//!
//! * `uris` must name local absolute paths (`file://`, no host or `localhost`), and are passed on
//!   in GLib's spelling of the path they name; any other is dropped. OpenFile without `multiple`
//!   keeps the first, SaveFile needs exactly one, SaveFiles one per name it asked for, and a
//!   success without any is none (response 2).
//! * `choices` must name a choice the application offered and one of its options (`"true"` or
//!   `"false"` for a checkbox), each once.
//! * `current_filter` must be one of the filters the application gave; the reply carries the
//!   portal's own copy of it, never the chooser's.
//! * `writable` belongs to OpenFile only.

use skarn_file_chooser::ipc::{self, Filter, FsPath, Request, RequestKind};
use skarn_file_chooser::uri;
use zbus::zvariant::Value;

use crate::dbus::options::{self, Options, Reply, Response, Results};

/// The most names a SaveFiles passes on: as many as the chooser takes. More than any other list
/// option may hold ([`options::MAX_ENTRIES`]): a few hundred files to save is not unreasonable.
pub const MAX_FILES: usize = ipc::limits::FILES;

/// A FileChooser call's arguments besides its options.
#[derive(Clone, Copy, Debug)]
pub struct Call<'a> {
    /// The Request object's path.
    pub handle: &'a str,
    pub app_id: &'a str,
    /// Already bounded ([`options::parent_window`]).
    pub parent_window: &'a str,
    pub title: &'a str,
}

/// The chooser's request for a call of `kind`: the options the method takes, under their own
/// names (contract §4.2).
pub fn request(kind: RequestKind, call: Call<'_>, options: &Options) -> Request {
    let mut request = Request::new(kind);
    request.handle = call.handle.to_owned();
    request.app_id = call.app_id.to_owned();
    request.parent_window = call.parent_window.to_owned();
    request.title = call.title.to_owned();
    let json = &mut request.options;
    json.accept_label = options::get(options, "accept_label");
    json.modal = options::get(options, "modal");
    json.choices = options::get(options, "choices");
    json.current_folder = path(options, "current_folder");
    match request.kind {
        RequestKind::OpenFile => {
            json.multiple = options::get(options, "multiple");
            json.directory = options::get(options, "directory");
            json.filters = options::get(options, "filters");
            json.current_filter = options::get(options, "current_filter");
        }
        RequestKind::SaveFile => {
            json.filters = options::get(options, "filters");
            json.current_filter = options::get(options, "current_filter");
            json.current_name = options::get(options, "current_name");
            json.current_file = path(options, "current_file");
        }
        RequestKind::SaveFiles => json.files = files(options),
    }
    request
}

/// Whether Skarn is to make the dialog modal: unless the application said no (absent means
/// yes, the D-Bus default).
pub fn modal(request: &Request) -> bool {
    request.options.modal != Some(false)
}

/// The path option `key` (`ay`), without its trailing NUL.
fn path(options: &Options, key: &str) -> Option<FsPath> {
    options::get::<Vec<u8>>(options, key).map(FsPath::from_dbus)
}

/// SaveFiles' `files` (`aay`), each name without its trailing NUL. Up to [`MAX_FILES`] names of
/// up to [`options::MAX_STRING`] bytes; more, or a longer one, and the option is left out with a
/// warning, as every oversized option is.
fn files(options: &Options) -> Option<Vec<FsPath>> {
    let value = options.get("files")?;
    let names = match value.try_clone().map(Value::from).map(Value::downcast::<Vec<Vec<u8>>>) {
        Ok(Ok(names)) => names,
        _ => {
            tracing::warn!(
                "ignoring option \"files\": it has the wrong type ({})",
                value.value_signature()
            );
            return None;
        }
    };
    if names.len() > MAX_FILES {
        tracing::warn!("ignoring option \"files\": it holds {} names", names.len());
        return None;
    }
    if let Some(name) = names.iter().find(|name| name.len() > options::MAX_STRING) {
        tracing::warn!("ignoring option \"files\": it holds a name of {} bytes", name.len());
        return None;
    }
    Some(names.into_iter().map(FsPath::from_dbus).collect())
}

/// The reply to `request` that the chooser's `response` stands for, once checked (see the
/// [module docs](self)). An answer of another IPC version may mean something else by the same
/// fields: it is none.
pub fn reply(request: &Request, response: &ipc::Response) -> Reply {
    if response.version != ipc::IPC_VERSION {
        tracing::warn!("the file chooser answered in IPC version {}", response.version);
        return Response::Other.reply();
    }
    match response.response {
        ipc::Response::SUCCESS => success(request, &response.results),
        ipc::Response::CANCELLED => Response::Cancelled.reply(),
        ipc::Response::OTHER => {
            let error = response.error.as_deref().unwrap_or("no reason given");
            tracing::warn!("the file chooser failed: {error}");
            Response::Other.reply()
        }
        other => {
            tracing::warn!("the file chooser answered with response {other}, which does not exist");
            Response::Other.reply()
        }
    }
}

/// The reply to a success: the results that pass the checks, or response 2 when the URIs do
/// not.
fn success(request: &Request, results: &ipc::Results) -> Reply {
    let Some(uris) = uris(request, results.uris.as_deref().unwrap_or_default()) else {
        return Response::Other.reply();
    };
    let mut reply = Results::new();
    options::insert(&mut reply, "uris", uris);
    let chosen = choices(request, results.choices.as_deref().unwrap_or_default());
    if !chosen.is_empty() {
        options::insert(&mut reply, "choices", chosen);
    }
    if request.kind != RequestKind::SaveFiles
        && let Some(filter) = current_filter(request, results.current_filter.as_ref())
    {
        options::insert(&mut reply, "current_filter", filter);
    }
    if request.kind == RequestKind::OpenFile
        && let Some(writable) = results.writable
    {
        options::insert(&mut reply, "writable", writable);
    }
    options::success(reply)
}

/// `uri` as the portal passes it on, if it names a local absolute path: `file:` with no host or
/// `localhost`, in GLib's spelling of the path it names (which is how the chooser writes it).
/// A query or a fragment, which the chooser never writes (it escapes `?` and `#`), leaves the
/// file in doubt: such a URI names none.
pub fn local_uri(uri: &str) -> Option<String> {
    if uri.contains(['?', '#']) {
        return None;
    }
    uri::file_uri(&uri::decode_file_uri(uri)?)
}

/// The scheme of `uri` for the log, which gets no more of a URI the chooser should not have
/// returned: the file it names is the user's business.
fn scheme(uri: &str) -> &str {
    match uri.split_once(':') {
        Some((scheme, _))
            if !scheme.is_empty()
                && scheme.len() <= 32
                && scheme
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"+-.".contains(&byte)) =>
        {
            scheme
        }
        _ => "(none)",
    }
}

/// The URIs of a success that name local files, as many as the method returns; `None` when
/// they are not what the request asked for.
fn uris(request: &Request, returned: &[String]) -> Option<Vec<String>> {
    let mut uris: Vec<String> = returned
        .iter()
        .filter_map(|returned| {
            let local = local_uri(returned);
            if local.is_none() {
                tracing::warn!(
                    "dropping a URI of the scheme {} and {} bytes that the file chooser returned: not a local file",
                    scheme(returned),
                    returned.len()
                );
            }
            local
        })
        .collect();
    let kind = request.kind.as_str();
    match request.kind {
        RequestKind::OpenFile => {
            if request.options.multiple != Some(true) && uris.len() > 1 {
                tracing::warn!(
                    "the file chooser returned {} files for a single one: keeping the first",
                    uris.len()
                );
                uris.truncate(1);
            }
        }
        RequestKind::SaveFile => {
            if uris.len() != 1 {
                tracing::warn!("the file chooser returned {} files to save one", uris.len());
                return None;
            }
        }
        RequestKind::SaveFiles => {
            let asked = request.options.files.as_ref().map_or(0, Vec::len);
            if uris.len() != asked {
                tracing::warn!("the file chooser returned {} files to save {asked}", uris.len());
                return None;
            }
        }
    }
    if uris.is_empty() {
        tracing::warn!("the file chooser succeeded without a file ({kind})");
        return None;
    }
    Some(uris)
}

/// The choices of a success that name a choice the request offered and one of its options,
/// each once, in the order returned.
fn choices(request: &Request, returned: &[(String, String)]) -> Vec<(String, String)> {
    let offered = request.options.choices.as_deref().unwrap_or_default();
    let mut chosen: Vec<(String, String)> = Vec::new();
    for (id, value) in returned {
        let Some((_, _, options, _)) = offered.iter().find(|choice| choice.0 == *id) else {
            tracing::warn!("dropping the file chooser's value of a choice the application did not offer");
            continue;
        };
        let valid = if options.is_empty() {
            value == "true" || value == "false"
        } else {
            options.iter().any(|(option, _)| option == value)
        };
        if !valid {
            tracing::warn!(id, "dropping a value of the choice that it does not offer");
        } else if chosen.iter().any(|(known, _)| known == id) {
            tracing::warn!(id, "dropping a second value of the choice");
        } else {
            chosen.push((id.clone(), value.clone()));
        }
    }
    chosen
}

/// The portal's own copy of the filter the chooser says was selected, if it is one of those
/// the request gave: its `filters` or its `current_filter`.
fn current_filter(request: &Request, returned: Option<&Filter>) -> Option<Filter> {
    let returned = returned?;
    let given = &request.options;
    let own = given
        .filters
        .iter()
        .flatten()
        .chain(&given.current_filter)
        .find(|filter| *filter == returned)
        .cloned();
    if own.is_none() {
        tracing::warn!("dropping the current filter of the file chooser's answer: the application gave no such filter");
    }
    own
}

#[cfg(test)]
mod tests {
    use super::*;
    use skarn_file_chooser::ipc::{Choice, Context};
    use zbus::zvariant::{OwnedValue, StructureBuilder};

    fn vardict(entries: Vec<(&str, Value<'static>)>) -> Options {
        entries
            .into_iter()
            .map(|(key, value)| (key.to_owned(), OwnedValue::try_from(value).unwrap()))
            .collect()
    }

    const CALL: Call<'static> = Call {
        handle: "/org/freedesktop/portal/desktop/request/1_73/gtk3829",
        app_id: "org.gnome.Loupe",
        parent_window: "wayland:Rj9sWb5cQ2zhH3X1k0aB8dLmNpQrStUv",
        title: "Open Images",
    };

    fn images() -> Filter {
        (
            "Images".into(),
            vec![(0, "*.png".into()), (0, "*.[jJ][pP][gG]".into()), (1, "image/*".into())],
        )
    }

    fn all_files() -> Filter {
        ("All files".into(), vec![(0, "*".into())])
    }

    fn encoding() -> Choice {
        (
            "encoding".into(),
            "Encoding".into(),
            vec![
                ("utf8".into(), "Unicode (UTF-8)".into()),
                ("latin15".into(), "Western".into()),
            ],
            "latin15".into(),
        )
    }

    fn reencode() -> Choice {
        ("reencode".into(), "Reencode".into(), Vec::new(), "false".into())
    }

    /// Every option a FileChooser method knows, as the frontend forwards them.
    fn every_option() -> Options {
        let filter = StructureBuilder::new()
            .add_field("Images")
            .append_field(Value::from(images().1))
            .build()
            .unwrap();
        vardict(vec![
            ("accept_label", Value::from("_Open")),
            ("modal", Value::from(true)),
            ("multiple", Value::from(true)),
            ("directory", Value::from(false)),
            ("filters", Value::from(vec![images(), all_files()])),
            ("current_filter", Value::from(filter)),
            ("choices", Value::from(vec![encoding(), reencode()])),
            ("current_name", Value::from("report.pdf")),
            ("current_folder", Value::from(b"/mnt/HDD/Pictures\0".to_vec())),
            ("current_file", Value::from(b"/home/u/r\xe9sum\xe9.txt\0".to_vec())),
            (
                "files",
                Value::from(vec![b"report.pdf\0".to_vec(), b"data\xff.bin\0".to_vec()]),
            ),
            ("handle_token", Value::from("t1")),
        ])
    }

    #[test]
    fn open_file_takes_its_own_options() {
        let request = request(RequestKind::OpenFile, CALL, &every_option());
        assert_eq!(request.version, ipc::IPC_VERSION);
        assert_eq!(request.kind, RequestKind::OpenFile);
        assert_eq!(request.handle, CALL.handle);
        assert_eq!(request.app_id, CALL.app_id);
        assert_eq!(request.parent_window, CALL.parent_window);
        assert_eq!(request.title, CALL.title);
        assert_eq!(
            request.options,
            ipc::Options {
                accept_label: Some("_Open".into()),
                modal: Some(true),
                multiple: Some(true),
                directory: Some(false),
                filters: Some(vec![images(), all_files()]),
                current_filter: Some(images()),
                choices: Some(vec![encoding(), reencode()]),
                current_folder: Some(FsPath::Utf8("/mnt/HDD/Pictures".into())),
                ..ipc::Options::default()
            }
        );
        assert_eq!(request.context, Context::default(), "Skarn's parent comes later");
    }

    /// The first request line of the contract's examples (§4.5), from the call it stands for.
    #[test]
    fn the_contracts_example_request() {
        let mut options = every_option();
        options.remove("directory");
        let call = Call { app_id: "", ..CALL };
        let mut request = request(RequestKind::OpenFile, call, &options);
        request.context.parent_app_id = Some("org.gnome.Loupe".into());
        assert_eq!(
            request.to_json_line(),
            concat!(
                r#"{"version":1,"kind":"open_file","handle":"/org/freedesktop/portal/desktop/request/1_73/gtk3829","#,
                r#""app_id":"","parent_window":"wayland:Rj9sWb5cQ2zhH3X1k0aB8dLmNpQrStUv","title":"Open Images","#,
                r#""options":{"accept_label":"_Open","modal":true,"multiple":true,"#,
                r#""filters":[["Images",[[0,"*.png"],[0,"*.[jJ][pP][gG]"],[1,"image/*"]]],["All files",[[0,"*"]]]],"#,
                r#""current_filter":["Images",[[0,"*.png"],[0,"*.[jJ][pP][gG]"],[1,"image/*"]]],"#,
                r#""choices":[["encoding","Encoding",[["utf8","Unicode (UTF-8)"],["latin15","Western"]],"latin15"],"#,
                r#"["reencode","Reencode",[],"false"]],"current_folder":"/mnt/HDD/Pictures"},"#,
                r#""context":{"parent_app_id":"org.gnome.Loupe"}}"#,
                "\n"
            )
        );
    }

    #[test]
    fn save_file_and_save_files_take_theirs() {
        let options = every_option();
        let save = request(RequestKind::SaveFile, CALL, &options).options;
        assert_eq!(
            save,
            ipc::Options {
                accept_label: Some("_Open".into()),
                modal: Some(true),
                filters: Some(vec![images(), all_files()]),
                current_filter: Some(images()),
                choices: Some(vec![encoding(), reencode()]),
                current_name: Some("report.pdf".into()),
                current_folder: Some(FsPath::Utf8("/mnt/HDD/Pictures".into())),
                // Not UTF-8: the bytes, without the NUL.
                current_file: Some(FsPath::Bytes(b"/home/u/r\xe9sum\xe9.txt".to_vec())),
                ..ipc::Options::default()
            }
        );
        let files = request(RequestKind::SaveFiles, CALL, &options).options;
        assert_eq!(
            files,
            ipc::Options {
                accept_label: Some("_Open".into()),
                modal: Some(true),
                choices: Some(vec![encoding(), reencode()]),
                current_folder: Some(FsPath::Utf8("/mnt/HDD/Pictures".into())),
                files: Some(vec![
                    FsPath::Utf8("report.pdf".into()),
                    FsPath::Bytes(b"data\xff.bin".to_vec())
                ]),
                ..ipc::Options::default()
            }
        );
        // The JSON has the bytes as an array, and nothing absent as null.
        let line = request(RequestKind::SaveFiles, CALL, &options).to_json_line();
        assert!(
            line.contains(r#""files":["report.pdf",[100,97,116,97,255,46,98,105,110]]"#),
            "{line}"
        );
        assert!(!line.contains("null"), "{line}");
    }

    #[test]
    fn odd_options_are_left_out() {
        let options = vardict(vec![
            ("accept_label", Value::from(7u32)),
            ("multiple", Value::from("yes")),
            ("current_folder", Value::from("/not/bytes")),
            ("filters", Value::from(vec![("x", 0u32)])),
            // A path without its NUL is taken as it is.
            ("current_file", Value::from(b"/home/u/a".to_vec())),
        ]);
        let request = request(RequestKind::SaveFile, CALL, &options);
        assert_eq!(
            request.options,
            ipc::Options {
                current_file: Some(FsPath::Utf8("/home/u/a".into())),
                ..ipc::Options::default()
            }
        );
        let open = super::request(RequestKind::OpenFile, CALL, &options);
        assert_eq!(open.options, ipc::Options::default());
    }

    #[test]
    fn save_files_takes_more_names_than_other_lists() {
        let names = |count: usize, len: usize| {
            let names: Vec<Vec<u8>> = (0..count).map(|n| format!("{n:0len$}\0").into_bytes()).collect();
            vardict(vec![("files", Value::from(names))])
        };
        let many = request(RequestKind::SaveFiles, CALL, &names(options::MAX_ENTRIES + 1, 8));
        assert_eq!(
            many.options.files.map(|files| files.len()),
            Some(options::MAX_ENTRIES + 1)
        );
        let too_many = request(RequestKind::SaveFiles, CALL, &names(MAX_FILES + 1, 1));
        assert_eq!(too_many.options.files, None);
        let too_long = request(RequestKind::SaveFiles, CALL, &names(2, options::MAX_STRING + 1));
        assert_eq!(too_long.options.files, None);
        let wrong = vardict(vec![("files", Value::from(vec!["a", "b"]))]);
        assert_eq!(request(RequestKind::SaveFiles, CALL, &wrong).options.files, None);
    }

    #[test]
    fn modal_unless_the_application_says_no() {
        let modal = |entries| modal(&request(RequestKind::OpenFile, CALL, &vardict(entries)));
        assert!(modal(Vec::new()), "absent is the D-Bus default");
        assert!(modal(vec![("modal", Value::from(true))]));
        assert!(!modal(vec![("modal", Value::from(false))]));
        assert!(modal(vec![("modal", Value::from(0u32))]), "of the wrong type: absent");
    }

    fn open(multiple: bool) -> Request {
        let mut request = Request::new(RequestKind::OpenFile);
        request.options.multiple = Some(multiple);
        request.options.filters = Some(vec![images(), all_files()]);
        request.options.choices = Some(vec![encoding(), reencode()]);
        request
    }

    fn success_with(results: ipc::Results) -> ipc::Response {
        ipc::Response::success(results)
    }

    fn uris(uris: &[&str]) -> ipc::Results {
        ipc::Results {
            uris: Some(uris.iter().map(|uri| (*uri).to_owned()).collect()),
            ..ipc::Results::default()
        }
    }

    fn reply_uris(reply: &Reply) -> Vec<String> {
        assert_eq!(reply.0, 0, "{reply:?}");
        Vec::<String>::try_from(reply.1["uris"].try_clone().unwrap()).unwrap()
    }

    #[test]
    fn local_uris_are_spelled_as_glib_does() {
        assert_eq!(
            local_uri("file:///mnt/HDD/Pictures/a%20b.png").as_deref(),
            Some("file:///mnt/HDD/Pictures/a%20b.png")
        );
        assert_eq!(local_uri("FILE://localhost/tmp/x").as_deref(), Some("file:///tmp/x"));
        assert_eq!(local_uri("file:///tmp/%ff%41").as_deref(), Some("file:///tmp/%FFA"));
        assert_eq!(local_uri("file:///tmp/a b").as_deref(), Some("file:///tmp/a%20b"));
        for other in [
            "http://example.org/a",
            "file://otherhost/etc/passwd",
            "file:relative",
            "file:/one-slash",
            "file://",
            "/tmp/a",
            "file:///a%2Fb",
            "file:///a%00b",
            "file:///a%zz",
            "file:///tmp/x?y",
            "file:///tmp/x#y",
            "",
        ] {
            assert_eq!(local_uri(other), None, "{other}");
        }
    }

    #[test]
    fn schemes_are_all_the_log_gets() {
        assert_eq!(scheme("http://example.org/secret"), "http");
        assert_eq!(scheme("file:relative"), "file");
        assert_eq!(scheme("no scheme"), "(none)");
        assert_eq!(scheme("/tmp/a:b"), "(none)");
        assert_eq!(scheme(":x"), "(none)");
    }

    #[test]
    fn open_file_keeps_local_files() {
        let returned = uris(&["http://example.org/a", "file:///tmp/a", "file://localhost/tmp/b"]);
        let reply = reply(&open(true), &success_with(returned.clone()));
        assert_eq!(reply_uris(&reply), ["file:///tmp/a", "file:///tmp/b"]);
        // One file unless several were asked for.
        let reply = super::reply(&open(false), &success_with(returned));
        assert_eq!(reply_uris(&reply), ["file:///tmp/a"]);
        // No local file at all: nothing was chosen.
        let reply = super::reply(&open(true), &success_with(uris(&["http://example.org/a"])));
        assert_eq!(reply, Response::Other.reply());
        let reply = super::reply(&open(true), &success_with(ipc::Results::default()));
        assert_eq!(reply, Response::Other.reply());
    }

    #[test]
    fn saving_needs_a_file_per_name() {
        let save = Request::new(RequestKind::SaveFile);
        assert_eq!(
            reply_uris(&reply(&save, &success_with(uris(&["file:///tmp/a"])))),
            ["file:///tmp/a"]
        );
        let two = uris(&["file:///tmp/a", "file:///tmp/b"]);
        assert_eq!(reply(&save, &success_with(two.clone())), Response::Other.reply());
        let bad = uris(&["file:///tmp/a", "file://host/b"]);
        assert_eq!(reply_uris(&reply(&save, &success_with(bad.clone()))), ["file:///tmp/a"]);

        let mut files = Request::new(RequestKind::SaveFiles);
        files.options.files = Some(vec![FsPath::Utf8("a".into()), FsPath::Utf8("b".into())]);
        assert_eq!(
            reply_uris(&reply(&files, &success_with(two))),
            ["file:///tmp/a", "file:///tmp/b"]
        );
        assert_eq!(reply(&files, &success_with(bad)), Response::Other.reply());
        assert_eq!(
            reply(&files, &success_with(uris(&["file:///tmp/a"]))),
            Response::Other.reply()
        );
        // No names asked for: nothing to return, which is no success.
        let none = Request::new(RequestKind::SaveFiles);
        assert_eq!(reply(&none, &success_with(uris(&[]))), Response::Other.reply());
    }

    #[test]
    fn choices_must_be_offered() {
        let returned = ipc::Results {
            choices: Some(
                [
                    ("encoding", "utf8"),
                    ("reencode", "true"),
                    ("unknown", "x"),
                    ("encoding", "latin15"),
                    ("reencode", "yes"),
                ]
                .map(|(id, value)| (id.to_owned(), value.to_owned()))
                .to_vec(),
            ),
            ..uris(&["file:///tmp/a"])
        };
        let (response, results) = reply(&open(false), &success_with(returned));
        assert_eq!(response, 0);
        let choices = Vec::<(String, String)>::try_from(results["choices"].try_clone().unwrap()).unwrap();
        assert_eq!(
            choices,
            [("encoding".into(), "utf8".into()), ("reencode".into(), "true".into())]
        );
        assert_eq!(results["choices"].value_signature(), "a(ss)");
        // Nothing valid: no key.
        let returned = ipc::Results {
            choices: Some(vec![("unknown".into(), "x".into())]),
            ..uris(&["file:///tmp/a"])
        };
        let (_, results) = reply(&open(false), &success_with(returned));
        assert!(!results.contains_key("choices"));
    }

    #[test]
    fn the_current_filter_is_the_portals_own_copy() {
        let with = |filter: Filter| ipc::Results {
            current_filter: Some(filter),
            ..uris(&["file:///tmp/a"])
        };
        let (_, results) = reply(&open(false), &success_with(with(all_files())));
        assert_eq!(results["current_filter"].value_signature(), "(sa(us))");
        let filter = <(String, Vec<(u32, String)>)>::try_from(results["current_filter"].try_clone().unwrap()).unwrap();
        assert_eq!(filter, all_files());
        // A filter the application did not give, or one the chooser changed, is not returned.
        let (_, results) = reply(
            &open(false),
            &success_with(with(("Evil".into(), vec![(0, "*".into())]))),
        );
        assert!(!results.contains_key("current_filter"));
        let changed = ("Images".into(), vec![(0, "*.png".into())]);
        let (_, results) = reply(&open(false), &success_with(with(changed)));
        assert!(!results.contains_key("current_filter"));
        // A current filter given without a list counts as given.
        let mut unlisted = Request::new(RequestKind::SaveFile);
        unlisted.options.current_filter = Some(images());
        let (_, results) = reply(&unlisted, &success_with(with(images())));
        assert!(results.contains_key("current_filter"));
        // SaveFiles has no filters.
        let mut files = Request::new(RequestKind::SaveFiles);
        files.options.files = Some(vec![FsPath::Utf8("a".into())]);
        files.options.current_filter = Some(images());
        let (_, results) = reply(&files, &success_with(with(images())));
        assert!(!results.contains_key("current_filter"));
    }

    #[test]
    fn writable_is_open_files() {
        let writable = ipc::Results {
            writable: Some(true),
            ..uris(&["file:///tmp/a"])
        };
        let (_, results) = reply(&open(false), &success_with(writable.clone()));
        assert_eq!(bool::try_from(&results["writable"]), Ok(true));
        let (_, results) = reply(&Request::new(RequestKind::SaveFile), &success_with(writable));
        assert!(!results.contains_key("writable"));
    }

    #[test]
    fn other_responses_carry_nothing() {
        let request = open(false);
        let mut cancelled = ipc::Response::cancelled();
        // Results of a response that is no success are not passed on.
        cancelled.results = uris(&["file:///tmp/a"]);
        assert_eq!(reply(&request, &cancelled), Response::Cancelled.reply());
        assert_eq!(
            reply(&request, &ipc::Response::error("no display")),
            Response::Other.reply()
        );
        let mut unknown = ipc::Response::success(uris(&["file:///tmp/a"]));
        unknown.response = 3;
        assert_eq!(reply(&request, &unknown), Response::Other.reply());
        let mut newer = ipc::Response::success(uris(&["file:///tmp/a"]));
        newer.version = 2;
        assert_eq!(reply(&request, &newer), Response::Other.reply());
    }
}
