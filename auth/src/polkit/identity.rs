//! The identities polkitd offers (`a(sa{sv})`: `("unix-user", {"uid": u})`, `("unix-group",
//! {"gid": g})`), named for Skarn's dialog.
//!
//! Names come from the password and group databases, never from the request, and the current
//! user comes first when offered (the dialog preselects the first, as hyprpolkitagent does). Kinds
//! polkit may add later (`unix-netgroup`) are left out: the helper authenticates a user name only.

use std::collections::HashMap;

use skarn_panel_proto::auth::{Identity, IdentityKind};
use skarn_panel_proto::common::bounds;
use zbus::zvariant::OwnedValue;

/// An identity as polkitd sends it.
pub type WireIdentity = (String, HashMap<String, OwnedValue>);

/// The kind and number of a wire identity; `None` for a kind the agent does not handle or a
/// malformed one.
pub fn parse(identity: &WireIdentity) -> Option<(IdentityKind, u32)> {
    let (kind, details) = identity;
    let (kind, key) = match kind.as_str() {
        "unix-user" => (IdentityKind::User, "uid"),
        "unix-group" => (IdentityKind::Group, "gid"),
        _ => return None,
    };
    let value = details.get(key)?;
    let id = u32::try_from(value)
        .ok()
        .or_else(|| i32::try_from(value).ok().and_then(|id| u32::try_from(id).ok()))?;
    Some((kind, id))
}

/// The identities for Skarn: parsed, without repeats, the user `me` first when it is among them,
/// at most [`bounds::POLKIT_IDENTITIES`], each named by `name` (the number when it has none).
pub fn identities(
    offered: &[WireIdentity],
    me: u32,
    name: impl Fn(IdentityKind, u32) -> Option<String>,
) -> Vec<Identity> {
    let mut parsed: Vec<(IdentityKind, u32)> = Vec::new();
    for identity in offered.iter().filter_map(parse) {
        if !parsed.contains(&identity) {
            parsed.push(identity);
        }
    }
    if let Some(at) = parsed.iter().position(|&id| id == (IdentityKind::User, me)) {
        let mine = parsed.remove(at);
        parsed.insert(0, mine);
    }
    parsed.truncate(bounds::POLKIT_IDENTITIES);
    parsed
        .into_iter()
        .map(|(kind, id)| Identity {
            kind,
            id,
            name: super::clip(name(kind, id).unwrap_or_else(|| id.to_string()), bounds::STRING),
        })
        .collect()
}

/// The name of a user or group from the system's databases.
pub fn system_name(kind: IdentityKind, id: u32) -> Option<String> {
    match kind {
        IdentityKind::User => user_name(id),
        IdentityKind::Group => group_name(id),
    }
}

/// The login name of `uid` (`getpwuid_r`).
pub fn user_name(uid: u32) -> Option<String> {
    lookup(|buf| {
        let mut pwd = std::mem::MaybeUninit::<libc::passwd>::uninit();
        let mut result = std::ptr::null_mut();
        // `pwd`, `buf` and `result` outlive the call, and `buf`'s length is passed with it.
        let err = unsafe { libc::getpwuid_r(uid, pwd.as_mut_ptr(), buf.as_mut_ptr().cast(), buf.len(), &mut result) };
        // On success `result` points at `pwd`, whose `pw_name` points into `buf`.
        (err, (!result.is_null()).then(|| unsafe { (*result).pw_name }))
    })
}

/// The name of group `gid` (`getgrgid_r`).
pub fn group_name(gid: u32) -> Option<String> {
    lookup(|buf| {
        let mut grp = std::mem::MaybeUninit::<libc::group>::uninit();
        let mut result = std::ptr::null_mut();
        // As in `user_name`.
        let err = unsafe { libc::getgrgid_r(gid, grp.as_mut_ptr(), buf.as_mut_ptr().cast(), buf.len(), &mut result) };
        (err, (!result.is_null()).then(|| unsafe { (*result).gr_name }))
    })
}

/// Runs a `get*_r` call with a buffer that grows on `ERANGE`, and copies the name it found (a
/// pointer into the buffer) before the buffer goes.
fn lookup(mut call: impl FnMut(&mut [u8]) -> (i32, Option<*mut libc::c_char>)) -> Option<String> {
    let mut buf = vec![0u8; 4096];
    loop {
        let (err, name) = call(&mut buf);
        if err == libc::ERANGE && buf.len() < 1 << 20 {
            buf.resize(buf.len() * 2, 0);
            continue;
        }
        let name = name.filter(|name| err == 0 && !name.is_null())?;
        // `name` is a NUL-terminated string in `buf`, which is still alive.
        let name = unsafe { std::ffi::CStr::from_ptr(name) };
        return Some(name.to_string_lossy().into_owned());
    }
}

#[cfg(test)]
mod tests {
    use zbus::zvariant::Value;

    use super::*;

    fn user(uid: u32) -> WireIdentity {
        wire("unix-user", "uid", Value::U32(uid))
    }

    fn group(gid: u32) -> WireIdentity {
        wire("unix-group", "gid", Value::U32(gid))
    }

    fn wire(kind: &str, key: &str, value: Value<'static>) -> WireIdentity {
        (
            kind.to_owned(),
            HashMap::from([(key.to_owned(), OwnedValue::try_from(value).unwrap())]),
        )
    }

    fn names(kind: IdentityKind, id: u32) -> Option<String> {
        match (kind, id) {
            (IdentityKind::User, 0) => Some("root".into()),
            (IdentityKind::User, 1000) => Some("me".into()),
            (IdentityKind::Group, 998) => Some("wheel".into()),
            _ => None,
        }
    }

    #[test]
    fn users_and_groups_parse_and_other_kinds_do_not() {
        assert_eq!(parse(&user(1000)), Some((IdentityKind::User, 1000)));
        assert_eq!(parse(&group(998)), Some((IdentityKind::Group, 998)));
        assert_eq!(
            parse(&wire("unix-user", "uid", Value::I32(7))),
            Some((IdentityKind::User, 7))
        );
        assert_eq!(parse(&wire("unix-user", "uid", Value::I32(-1))), None);
        assert_eq!(parse(&wire("unix-user", "gid", Value::U32(1))), None);
        assert_eq!(parse(&wire("unix-user", "uid", Value::from("1000"))), None);
        assert_eq!(parse(&wire("unix-netgroup", "name", Value::from("x"))), None);
    }

    #[test]
    fn the_current_user_comes_first_and_everyone_is_named() {
        let offered = [user(0), group(998), user(1000), user(0), user(1234)];
        let got = identities(&offered, 1000, names);
        let summary: Vec<(IdentityKind, u32, &str)> = got
            .iter()
            .map(|identity| (identity.kind, identity.id, identity.name.as_str()))
            .collect();
        assert_eq!(
            summary,
            [
                (IdentityKind::User, 1000, "me"),
                (IdentityKind::User, 0, "root"),
                (IdentityKind::Group, 998, "wheel"),
                (IdentityKind::User, 1234, "1234"),
            ]
        );
        // Without the current user the order is polkit's.
        let got = identities(&[user(1234), user(0)], 1000, names);
        assert_eq!(got[0].id, 1234);
    }

    #[test]
    fn identities_are_bounded() {
        let offered: Vec<_> = (0..200).map(user).collect();
        assert_eq!(identities(&offered, 150, names).len(), bounds::POLKIT_IDENTITIES);
        assert_eq!(identities(&offered, 150, names)[0].id, 150);
        let long = |_, _| Some("x".repeat(bounds::STRING * 2));
        assert_eq!(identities(&[user(1)], 0, long)[0].name.len(), bounds::STRING);
    }

    #[test]
    fn the_databases_name_root() {
        assert_eq!(user_name(0).as_deref(), Some("root"));
        assert_eq!(group_name(0).as_deref(), Some("root"));
        assert_eq!(system_name(IdentityKind::User, u32::MAX - 7), None);
    }
}
