//! The settings dictionaries the service sends NetworkManager (05 §2.3, KDE notes B.5): a new
//! Wi-Fi profile for `AddAndActivateConnection`, and the edit of an existing one for the
//! autoconnect switch.
//!
//! A new profile is system-wide (no `permissions`), `autoconnect` is on, the priority is left
//! alone, `key-mgmt` follows the access point (SAE, WPA2-PSK, WPA-PSK, WEP, OWE, none) and the
//! IP sections are left out for NetworkManager to complete. **The password is borrowed**: the
//! dictionary holds a `&str` over the caller's page, and the type's `Debug` never prints a
//! secret.

use std::collections::HashMap;
use std::fmt;

use skarn_panel_proto::panel::{HiddenSecurity, WifiSecurity};
use zbus::zvariant::Value;

use super::model::{Dict, sanitize};

/// Setting keys whose values are secrets.
pub const SECRET_KEYS: &[&str] = &[
    "psk",
    "wep-key0",
    "wep-key1",
    "wep-key2",
    "wep-key3",
    "leap-password",
    "password",
    "private-key-password",
];

pub const SECURITY: &str = "802-11-wireless-security";

/// Why no settings could be made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsError {
    /// The security is not one the panel can create a profile for (enterprise, unsupported).
    Unsupported,
    /// A secured network needs a password, and none (or an unusable one) was given.
    NeedsPassword,
}

/// A new profile's settings, `a{sa{sv}}`, borrowing the password.
pub struct NewSettings<'a> {
    pub sections: HashMap<&'static str, HashMap<&'static str, Value<'a>>>,
}

impl fmt::Debug for NewSettings<'_> {
    /// Every value but a secret; a secret prints as `<redacted>`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut sections = f.debug_map();
        let mut names: Vec<_> = self.sections.keys().collect();
        names.sort();
        for name in names {
            let section = &self.sections[name];
            let mut keys: Vec<_> = section.keys().collect();
            keys.sort();
            let shown: Vec<String> = keys
                .into_iter()
                .map(|key| {
                    if SECRET_KEYS.contains(key) {
                        format!("{key}: <redacted>")
                    } else {
                        format!("{key}: {:?}", section[key])
                    }
                })
                .collect();
            sections.entry(name, &shown);
        }
        sections.finish()
    }
}

/// The security a hidden network's choice stands for.
pub fn hidden_security(security: HiddenSecurity) -> WifiSecurity {
    match security {
        HiddenSecurity::Open => WifiSecurity::None,
        HiddenSecurity::WpaPsk => WifiSecurity::Wpa2Psk,
        HiddenSecurity::Sae => WifiSecurity::Sae,
    }
}

/// Whether `secret` can be a password for `security`: WPA and SAE take 8 to 63 characters or 64
/// hex digits (NetworkManager rejects anything else), WEP 5 or 13 characters or 10 or 26 hex digits.
pub fn usable_secret(security: WifiSecurity, secret: &str) -> bool {
    let hex = |len: usize| secret.len() == len && secret.chars().all(|c| c.is_ascii_hexdigit());
    match security {
        WifiSecurity::WpaPsk | WifiSecurity::Wpa2Psk | WifiSecurity::Sae => {
            (8..=63).contains(&secret.chars().count()) || hex(64)
        }
        WifiSecurity::Wep => matches!(secret.len(), 5 | 13) || hex(10) || hex(26),
        _ => false,
    }
}

/// The settings of a new Wi-Fi profile for `ssid`.
pub fn new_wifi<'a>(
    ssid: &[u8],
    security: WifiSecurity,
    secret: Option<&'a str>,
    hidden: bool,
    uuid: &str,
) -> Result<NewSettings<'a>, SettingsError> {
    let (key_mgmt, password_key): (Option<&'static str>, Option<&'static str>) = match security {
        WifiSecurity::None => (None, None),
        WifiSecurity::Owe => (Some("owe"), None),
        WifiSecurity::Wep => (Some("none"), Some("wep-key0")),
        WifiSecurity::WpaPsk | WifiSecurity::Wpa2Psk => (Some("wpa-psk"), Some("psk")),
        WifiSecurity::Sae => (Some("sae"), Some("psk")),
        WifiSecurity::WpaEap | WifiSecurity::Wpa2Eap | WifiSecurity::Wpa3Eap | WifiSecurity::Unsupported => {
            return Err(SettingsError::Unsupported);
        }
    };
    let secret = match password_key {
        Some(_) => Some(
            secret
                .filter(|secret| usable_secret(security, secret))
                .ok_or(SettingsError::NeedsPassword)?,
        ),
        None => None,
    };

    let mut connection: HashMap<&'static str, Value<'a>> = HashMap::new();
    connection.insert("id", Value::from(sanitize(ssid)));
    connection.insert("uuid", Value::from(uuid.to_owned()));
    connection.insert("type", Value::from("802-11-wireless"));
    connection.insert("autoconnect", Value::from(true));

    let mut wireless: HashMap<&'static str, Value<'a>> = HashMap::new();
    wireless.insert("ssid", Value::from(ssid.to_vec()));
    wireless.insert("mode", Value::from("infrastructure"));
    if hidden {
        wireless.insert("hidden", Value::from(true));
    }

    let mut sections = HashMap::new();
    if let Some(key_mgmt) = key_mgmt {
        wireless.insert("security", Value::from(SECURITY));
        let mut section: HashMap<&'static str, Value<'a>> = HashMap::new();
        section.insert("key-mgmt", Value::from(key_mgmt));
        if let (Some(key), Some(secret)) = (password_key, secret) {
            section.insert(key, Value::from(secret));
        }
        sections.insert(SECURITY, section);
    }
    sections.insert("connection", connection);
    sections.insert("802-11-wireless", wireless);
    Ok(NewSettings { sections })
}

/// `dict` (a profile's `GetSettings`) with `connection.autoconnect` set.
pub fn with_autoconnect(mut dict: Dict, on: bool) -> Dict {
    let connection = dict.entry("connection".to_owned()).or_default();
    connection.insert(
        "autoconnect".to_owned(),
        Value::from(on).try_to_owned().expect("a bool has no fds"),
    );
    dict
}

/// The setting whose system-owned secrets an `Update` must carry along, when the profile has any
/// (05 §6, risk 1): a password setting whose flags say NetworkManager owns the secret.
pub fn secret_setting(dict: &Dict) -> Option<&'static str> {
    let security = dict.get(SECURITY)?;
    let key_mgmt = security
        .get("key-mgmt")
        .and_then(|value| String::try_from(value.try_clone().ok()?).ok())?;
    let flags = security
        .get("psk-flags")
        .and_then(|value| u32::try_from(value.try_clone().ok()?).ok())
        .unwrap_or(0);
    (flags == 0 && matches!(key_mgmt.as_str(), "wpa-psk" | "sae" | "none")).then_some(SECURITY)
}

/// Puts the secrets `secrets` (a `GetSecrets` answer) into `dict`, so that an `Update` of the
/// whole profile does not lose them.
pub fn merge_secrets(dict: &mut Dict, secrets: Dict) {
    for (setting, section) in secrets {
        dict.entry(setting).or_default().extend(section);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASSWORD: &str = "skarn-test-password";

    fn text(settings: &NewSettings<'_>, section: &str, key: &str) -> Option<String> {
        match settings.sections.get(section)?.get(key)? {
            Value::Str(text) => Some(text.to_string()),
            _ => None,
        }
    }

    #[test]
    fn a_wpa2_profile_is_system_wide_autoconnects_and_carries_the_password() {
        let settings = new_wifi(b"HomeNet", WifiSecurity::Wpa2Psk, Some(PASSWORD), false, "uuid-1").unwrap();
        assert_eq!(text(&settings, "connection", "id").as_deref(), Some("HomeNet"));
        assert_eq!(text(&settings, "connection", "uuid").as_deref(), Some("uuid-1"));
        assert_eq!(
            text(&settings, "connection", "type").as_deref(),
            Some("802-11-wireless")
        );
        assert_eq!(settings.sections["connection"]["autoconnect"], Value::from(true));
        assert!(
            !settings.sections["connection"].contains_key("permissions"),
            "system-wide"
        );
        assert!(!settings.sections["connection"].contains_key("autoconnect-priority"));
        assert_eq!(
            settings.sections["802-11-wireless"]["ssid"],
            Value::from(b"HomeNet".to_vec())
        );
        assert_eq!(
            text(&settings, "802-11-wireless", "mode").as_deref(),
            Some("infrastructure")
        );
        assert_eq!(
            text(&settings, "802-11-wireless", "security").as_deref(),
            Some(SECURITY)
        );
        assert!(!settings.sections["802-11-wireless"].contains_key("hidden"));
        assert_eq!(text(&settings, SECURITY, "key-mgmt").as_deref(), Some("wpa-psk"));
        assert_eq!(text(&settings, SECURITY, "psk").as_deref(), Some(PASSWORD));
        assert!(!settings.sections.contains_key("ipv4") && !settings.sections.contains_key("ipv6"));
    }

    #[test]
    fn key_management_follows_the_security() {
        let key_mgmt = |security, secret| {
            new_wifi(b"x", security, secret, false, "u")
                .ok()
                .and_then(|settings| text(&settings, SECURITY, "key-mgmt"))
        };
        assert_eq!(key_mgmt(WifiSecurity::Sae, Some(PASSWORD)).as_deref(), Some("sae"));
        assert_eq!(
            key_mgmt(WifiSecurity::WpaPsk, Some(PASSWORD)).as_deref(),
            Some("wpa-psk")
        );
        assert_eq!(key_mgmt(WifiSecurity::Owe, None).as_deref(), Some("owe"));
        assert_eq!(key_mgmt(WifiSecurity::Wep, Some("12345")).as_deref(), Some("none"));
        let wep = new_wifi(b"x", WifiSecurity::Wep, Some("12345"), false, "u").unwrap();
        assert_eq!(text(&wep, SECURITY, "wep-key0").as_deref(), Some("12345"));
        // An open network has no security section at all.
        let open = new_wifi(b"x", WifiSecurity::None, None, false, "u").unwrap();
        assert!(!open.sections.contains_key(SECURITY));
        assert!(!open.sections["802-11-wireless"].contains_key("security"));
    }

    #[test]
    fn hidden_networks_say_so() {
        let settings = new_wifi(b"Secret", WifiSecurity::None, None, true, "u").unwrap();
        assert_eq!(settings.sections["802-11-wireless"]["hidden"], Value::from(true));
    }

    #[test]
    fn enterprise_and_unusable_passwords_are_refused() {
        for security in [
            WifiSecurity::WpaEap,
            WifiSecurity::Wpa2Eap,
            WifiSecurity::Wpa3Eap,
            WifiSecurity::Unsupported,
        ] {
            assert_eq!(
                new_wifi(b"x", security, Some(PASSWORD), false, "u").unwrap_err(),
                SettingsError::Unsupported
            );
        }
        for secret in [None, Some(""), Some("short"), Some(&*"x".repeat(64))] {
            assert_eq!(
                new_wifi(b"x", WifiSecurity::Wpa2Psk, secret, false, "u").unwrap_err(),
                SettingsError::NeedsPassword,
                "{secret:?}"
            );
        }
        assert!(
            new_wifi(b"x", WifiSecurity::Wpa2Psk, Some(&"a".repeat(64)), false, "u").is_ok(),
            "64 hex digits"
        );
    }

    #[test]
    fn secrets_validate_like_networkmanager() {
        assert!(usable_secret(WifiSecurity::Wpa2Psk, "12345678"));
        assert!(!usable_secret(WifiSecurity::Wpa2Psk, "1234567"));
        assert!(usable_secret(WifiSecurity::Wpa2Psk, &"x".repeat(63)));
        assert!(
            !usable_secret(WifiSecurity::Wpa2Psk, &"x".repeat(64)),
            "64 characters must be hex"
        );
        assert!(usable_secret(WifiSecurity::Wpa2Psk, &"f".repeat(64)));
        assert!(usable_secret(WifiSecurity::Wep, "abcde") && usable_secret(WifiSecurity::Wep, "abcdefghijklm"));
        assert!(usable_secret(WifiSecurity::Wep, "0123456789") && usable_secret(WifiSecurity::Wep, &"a".repeat(26)));
        assert!(!usable_secret(WifiSecurity::Wep, "abcdef"));
        assert!(!usable_secret(WifiSecurity::None, "anything"));
    }

    #[test]
    fn no_secret_appears_in_the_debug_output() {
        let settings = new_wifi(b"HomeNet", WifiSecurity::Sae, Some(PASSWORD), false, "uuid-1").unwrap();
        let shown = format!("{settings:?}");
        assert!(!shown.contains(PASSWORD), "{shown}");
        assert!(
            shown.contains("psk: <redacted>") && shown.contains("HomeNet"),
            "{shown}"
        );
    }

    #[test]
    fn names_are_sanitised_but_the_ssid_bytes_are_kept() {
        let settings = new_wifi(b"A\x01\xE2\x80\xAEB", WifiSecurity::None, None, false, "u").unwrap();
        assert_eq!(
            text(&settings, "connection", "id").as_deref(),
            Some("A\u{FFFD}\u{FFFD}B")
        );
        assert_eq!(
            settings.sections["802-11-wireless"]["ssid"],
            Value::from(b"A\x01\xE2\x80\xAEB".to_vec())
        );
    }

    fn owned(value: impl Into<Value<'static>>) -> zbus::zvariant::OwnedValue {
        value.into().try_to_owned().unwrap()
    }

    #[test]
    fn the_autoconnect_edit_keeps_everything_else_and_secrets_are_merged_back() {
        let mut dict = Dict::new();
        dict.insert(
            "connection".into(),
            HashMap::from([
                ("id".to_owned(), owned("HomeNet")),
                ("autoconnect".to_owned(), owned(true)),
            ]),
        );
        dict.insert(
            SECURITY.into(),
            HashMap::from([
                ("key-mgmt".to_owned(), owned("wpa-psk")),
                ("psk-flags".to_owned(), owned(0u32)),
            ]),
        );
        assert_eq!(secret_setting(&dict), Some(SECURITY));
        let mut edited = with_autoconnect(dict, false);
        assert!(!bool::try_from(edited["connection"]["autoconnect"].try_clone().unwrap()).unwrap());
        assert!(edited["connection"].contains_key("id"));
        merge_secrets(
            &mut edited,
            Dict::from([(
                SECURITY.to_owned(),
                HashMap::from([("psk".to_owned(), owned(PASSWORD))]),
            )]),
        );
        assert!(edited[SECURITY].contains_key("psk") && edited[SECURITY].contains_key("key-mgmt"));
    }

    #[test]
    fn agent_owned_and_open_profiles_have_no_secret_to_carry() {
        let mut dict = Dict::new();
        dict.insert(
            SECURITY.into(),
            HashMap::from([
                ("key-mgmt".to_owned(), owned("wpa-psk")),
                ("psk-flags".to_owned(), owned(1u32)),
            ]),
        );
        assert_eq!(secret_setting(&dict), None, "agent-owned: NetworkManager holds nothing");
        assert_eq!(secret_setting(&Dict::new()), None, "an open or wired profile");
    }

    #[test]
    fn hidden_choices_map_to_securities() {
        assert_eq!(hidden_security(HiddenSecurity::Open), WifiSecurity::None);
        assert_eq!(hidden_security(HiddenSecurity::WpaPsk), WifiSecurity::Wpa2Psk);
        assert_eq!(hidden_security(HiddenSecurity::Sae), WifiSecurity::Sae);
    }
}
