//! `file://` URIs, written and read the way GLib does.
//!
//! The chooser answers with URIs (the FileChooser portal's `uris`), and GTK bookmarks, KDE
//! places and pasted locations come as URIs. A path is bytes, not text: [`file_uri`] encodes
//! the path's raw bytes, so a file name that is not UTF-8 survives the trip, and writes exactly
//! what GLib's `g_filename_to_uri` writes for the same path, so the frontend's
//! `g_file_new_for_uri` reads back the very file the user chose. [`decode_file_uri`] is the
//! inverse for local URIs.

use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

/// The `file://` URI of the absolute `path`; `None` for a relative path, which has no URI.
///
/// Letters, digits, `- . _ ~ / : @` and the sub-delimiters but `;` stay as they are, as GLib
/// leaves them; every other byte, among them space, `#`, `%`, `?`, `;`, `[`, `]`, controls,
/// the bytes of non-ASCII UTF-8 and bytes that are not UTF-8 at all, becomes `%XX` with
/// upper-case hex digits.
pub fn file_uri(path: &Path) -> Option<String> {
    if !path.is_absolute() {
        return None;
    }
    let bytes = path.as_os_str().as_bytes();
    let mut uri = String::with_capacity("file://".len() + bytes.len());
    uri.push_str("file://");
    for &byte in bytes {
        if is_path_safe(byte) {
            uri.push(char::from(byte));
        } else {
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            uri.push('%');
            uri.push(char::from(HEX[usize::from(byte >> 4)]));
            uri.push(char::from(HEX[usize::from(byte & 0xF)]));
        }
    }
    Some(uri)
}

/// Whether GLib keeps `byte` as it is in the path of a URI (`UNSAFE_PATH` in `gconvert.c`):
/// letters, digits, `- . _ ~`, `/`, `:`, `@` and the sub-delimiters except `;`.
fn is_path_safe(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"-._~/!$&'()*+,=:@".contains(&byte)
}

/// The local path a URI names, or `None` if it names none.
///
/// Accepts `file:///path` and `file://localhost/path`, the scheme and host in any case, and
/// percent-decodes the path to bytes (`%xx` in either case). A query or fragment is ignored,
/// as GLib ignores it. `None` for another scheme or host, a malformed escape, and an escaped
/// `/` or NUL, which GLib refuses as well: an escaped `/` would name a different file than
/// the URI's segments spell, and no path contains a NUL.
pub fn decode_file_uri(uri: &str) -> Option<PathBuf> {
    let rest = strip_prefix_ignore_case(uri, "file://")?;
    let path = if rest.starts_with('/') {
        rest
    } else {
        strip_prefix_ignore_case(rest, "localhost").filter(|path| path.starts_with('/'))?
    };
    let path = path.split(['?', '#']).next().unwrap_or_default();
    percent_decode(path).map(|bytes| PathBuf::from(OsString::from_vec(bytes)))
}

/// `text` without `prefix`, compared ignoring ASCII case.
fn strip_prefix_ignore_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix).then(|| &text[prefix.len()..])
}

/// `text` with every `%xx` replaced by its byte; `None` for a broken escape or an escaped `/`
/// or NUL.
fn percent_decode(text: &str) -> Option<Vec<u8>> {
    fn hex_digit(byte: u8) -> Option<u8> {
        char::from(byte).to_digit(16).map(|digit| digit as u8)
    }

    let mut out = Vec::with_capacity(text.len());
    let mut bytes = text.bytes();
    while let Some(byte) = bytes.next() {
        if byte != b'%' {
            out.push(byte);
            continue;
        }
        let high = hex_digit(bytes.next()?)?;
        let low = hex_digit(bytes.next()?)?;
        match (high << 4) | low {
            b'/' | 0 => return None,
            decoded => out.push(decoded),
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uri(path: &[u8]) -> Option<String> {
        file_uri(Path::new(std::ffi::OsStr::from_bytes(path)))
    }

    /// What `g_filename_to_uri` (GLib 2.88) returns for the same paths.
    #[test]
    fn encodes_like_glib() {
        let cases: &[(&[u8], &str)] = &[
            (b"/", "file:///"),
            (b"/a/b/", "file:///a/b/"),
            (b"/mnt/HDD/Pictures/a b.png", "file:///mnt/HDD/Pictures/a%20b.png"),
            ("/x y#%?[]é".as_bytes(), "file:///x%20y%23%25%3F%5B%5D%C3%A9"),
            (b"/a;b", "file:///a%3Bb"),
            (b"/!$&'()*+,=:@~-._", "file:///!$&'()*+,=:@~-._"),
            (b"/\"<>\\^`{|}", "file:///%22%3C%3E%5C%5E%60%7B%7C%7D"),
            (b"/tmp/a\tb\x7f", "file:///tmp/a%09b%7F"),
            (b"/a\xffb", "file:///a%FFb"),
            (
                "/home/u/Documents/Résumé 2024 (final).pdf".as_bytes(),
                "file:///home/u/Documents/R%C3%A9sum%C3%A9%202024%20(final).pdf",
            ),
        ];
        for &(path, expected) in cases {
            assert_eq!(
                uri(path).as_deref(),
                Some(expected),
                "{:?}",
                String::from_utf8_lossy(path)
            );
        }
    }

    #[test]
    fn relative_paths_have_no_uri() {
        assert_eq!(uri(b"rel/x"), None);
        assert_eq!(uri(b""), None);
    }

    #[test]
    fn decoding_inverts_encoding() {
        let paths: &[&[u8]] = &[
            b"/",
            b"/a b/c#d%e?f[g]h",
            "/é/Résumé".as_bytes(),
            b"/a\xffb\x01",
            b"/a;b",
        ];
        for &path in paths {
            let encoded = uri(path).unwrap();
            let decoded = decode_file_uri(&encoded).unwrap();
            assert_eq!(decoded.as_os_str().as_bytes(), path, "{encoded}");
        }
    }

    #[test]
    fn decodes_local_uris_only() {
        let decode = |uri: &str| decode_file_uri(uri).map(|path| path.into_os_string().into_vec());
        assert_eq!(decode("file:///a%20b"), Some(b"/a b".to_vec()));
        assert_eq!(decode("file:///a%c3%a9"), Some("/aé".as_bytes().to_vec()));
        assert_eq!(decode("file:///a%FF"), Some(b"/a\xff".to_vec()));
        assert_eq!(decode("file://localhost/x"), Some(b"/x".to_vec()));
        assert_eq!(decode("FILE://LOCALHOST/x"), Some(b"/x".to_vec()));
        // GLib drops a query and a fragment.
        assert_eq!(decode("file:///a?b"), Some(b"/a".to_vec()));
        assert_eq!(decode("file:///a#b"), Some(b"/a".to_vec()));

        assert_eq!(decode("file://host/x"), None);
        assert_eq!(decode("file://localhost:80/x"), None);
        assert_eq!(decode("file://localhostx/x"), None);
        assert_eq!(decode("sftp://host/x"), None);
        assert_eq!(decode("https:///x"), None);
        assert_eq!(decode("file:/x"), None);
        assert_eq!(decode("file:"), None);
        assert_eq!(decode("/plain/path"), None);
        // Escapes GLib refuses.
        assert_eq!(decode("file:///a%2Fb"), None);
        assert_eq!(decode("file:///a%2fb"), None);
        assert_eq!(decode("file:///a%00b"), None);
        assert_eq!(decode("file:///a%zz"), None);
        assert_eq!(decode("file:///a%4"), None);
        assert_eq!(decode("file:///a%"), None);
    }

    #[test]
    fn a_multibyte_prefix_does_not_panic() {
        assert_eq!(decode_file_uri("fïle:///x"), None);
        assert_eq!(decode_file_uri("file://lócalhost/x"), None);
    }
}
