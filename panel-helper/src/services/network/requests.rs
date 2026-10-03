//! The requests Skarn sends the network service (05 §2.3): each is one or two calls on
//! NetworkManager, answered `Ok` as soon as the call was accepted (the work's progress is the
//! row's state), or with the reason it was not. Every call is non-interactive: a polkit
//! "challenge" is `Denied`.

use std::io::Read;

use skarn_panel_proto::panel::{
    Answer, ConnState, Failure, NetRowId, PromptRef, Req, RowKind, WifiRadio, WifiSecurity,
};
use tokio::time::Instant;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, Value};

use super::super::dbus_objects::ObjectCache;
use super::super::rfkill;
use super::model::{self, Dict, RowMeta};
use super::nm::{self, Attempt, CallError, State};
use super::settings;

/// A request's failure from a call's.
pub fn failure_of(err: CallError) -> Failure {
    match err {
        CallError::Timeout => Failure::Failed(err.to_string()),
        CallError::Dbus(zbus::Error::MethodError(name, detail, _)) => {
            if model::is_denial(name.as_str()) {
                Failure::Denied
            } else {
                Failure::Failed(shorten(&format!("{}: {}", name.as_str(), detail.unwrap_or_default())))
            }
        }
        CallError::Dbus(err) => Failure::Failed(shorten(&err.to_string())),
    }
}

/// An error text the panel may carry: control characters out, at most 256 bytes.
fn shorten(text: &str) -> String {
    let clean: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let mut end = clean.len().min(256);
    while !clean.is_char_boundary(end) {
        end -= 1;
    }
    clean[..end].to_owned()
}

/// A random version 4 UUID, from the kernel.
pub fn random_uuid() -> String {
    let mut bytes = [0u8; 16];
    if std::fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .is_err()
    {
        // Never reached on a machine with a kernel; the time is better than a constant.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        bytes = nanos.to_le_bytes();
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: Vec<String> = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        hex[0..4].concat(),
        hex[4..6].concat(),
        hex[6..8].concat(),
        hex[8..10].concat(),
        hex[10..16].concat()
    )
}

fn path(text: &str) -> Result<ObjectPath<'_>, Failure> {
    ObjectPath::try_from(text).map_err(|err| Failure::Failed(err.to_string()))
}

fn meta(state: &State<'_>, row: NetRowId) -> Result<RowMeta, Failure> {
    state.model.meta.get(&row).cloned().ok_or(Failure::Gone)
}

fn conn_of(state: &State<'_>, row: NetRowId) -> ConnState {
    state
        .model
        .rows
        .iter()
        .find(|candidate| candidate.id == row)
        .map_or(ConnState::Idle, |row| row.conn)
}

/// Carries out `req`.
pub async fn handle(state: &mut State<'_>, cache: &ObjectCache, req: Req) -> Result<Answer, Failure> {
    match req {
        Req::NetSetWifi { on } => set_wifi(state, on).await,
        Req::NetScan => {
            let now = Instant::now();
            if state
                .cx
                .watch
                .borrow()
                .contains(skarn_panel_proto::panel::WatchSet::NETWORK)
            {
                state.scanner.manual(now);
            }
            Ok(Answer::Ok)
        }
        Req::NetSetAirplane { on } => set_airplane(state, cache, on),
        Req::NetActivate { row } => activate(state, row).await,
        Req::NetDisconnect { row } => disconnect(state, row).await,
        Req::NetForget { row } => forget(state, row).await,
        Req::NetSetAutoconnect { row, on } => set_autoconnect(state, cache, row, on).await,
        Req::PromptDecision {
            prompt: PromptRef::Net(id),
            ..
        } => {
            // A prompt that needs text is answered by `PromptSecret`; a decision on it is a cancel.
            if state.cancel_prompt(cache, id) {
                Ok(Answer::Ok)
            } else {
                Err(Failure::Gone)
            }
        }
        Req::PromptDecision { .. } => Err(Failure::Gone),
        other => Err(Failure::Invalid(format!("not a network request: {other:?}"))),
    }
}

async fn set_wifi(state: &mut State<'_>, on: bool) -> Result<Answer, Failure> {
    match state.model.status.as_ref().map(|status| status.wifi) {
        Some(WifiRadio::Present {
            hardware_enabled: true, ..
        }) => {}
        Some(WifiRadio::Present { .. }) => return Err(Failure::Invalid("the hardware switch has Wi-Fi off".into())),
        _ => return Err(Failure::Invalid("there is no Wi-Fi device".into())),
    }
    let body = (model::MANAGER, "WirelessEnabled", Value::from(on));
    nm::call(state.bus, model::MANAGER_PATH, nm::PROPERTIES, "Set", &body)
        .await
        .map_err(failure_of)?;
    Ok(Answer::Ok)
}

fn set_airplane(state: &mut State<'_>, cache: &ObjectCache, on: bool) -> Result<Answer, Failure> {
    let path = rfkill::path(&state.cx.seams);
    rfkill::set_airplane(&path, on).map_err(|err| Failure::Failed(shorten(&format!("rfkill: {err}"))))?;
    state.read_rfkill();
    state.republish(cache);
    Ok(Answer::Ok)
}

async fn activate(state: &mut State<'_>, row: NetRowId) -> Result<Answer, Failure> {
    let meta = meta(state, row)?;
    if matches!(conn_of(state, row), ConnState::Activating | ConnState::Deactivating) {
        return Err(Failure::Busy);
    }
    let device = path(&meta.device)?;
    // The row's last failure is history now.
    state.failures.remove(&meta.key);
    let mut fresh_profile = None;
    match (&meta.profile, meta.kind) {
        (Some(profile), _) => {
            let none = path("/")?;
            let ap = match &meta.ap {
                Some(ap) => path(ap)?,
                None => none,
            };
            let body = (path(profile)?, device, ap);
            nm::call(
                state.bus,
                model::MANAGER_PATH,
                model::MANAGER,
                "ActivateConnection",
                &body,
            )
            .await
            .map_err(failure_of)?;
        }
        (None, RowKind::Wired) => {
            let body = (path("/")?, device, path("/")?);
            nm::call(
                state.bus,
                model::MANAGER_PATH,
                model::MANAGER,
                "ActivateConnection",
                &body,
            )
            .await
            .map_err(failure_of)?;
        }
        (None, RowKind::Wifi) => match meta.security {
            WifiSecurity::None | WifiSecurity::Owe => {
                fresh_profile = Some(add_and_activate(state, &meta, None, false).await?);
            }
            WifiSecurity::Wep | WifiSecurity::WpaPsk | WifiSecurity::Wpa2Psk | WifiSecurity::Sae => {
                return Err(Failure::Invalid("this network needs a password".into()));
            }
            WifiSecurity::WpaEap | WifiSecurity::Wpa2Eap | WifiSecurity::Wpa3Eap | WifiSecurity::Unsupported => {
                return Err(Failure::Invalid(
                    "this kind of network is set up in Network settings".into(),
                ));
            }
        },
    }
    state.attempts.insert(
        meta.device.clone(),
        Attempt {
            row: meta.key.clone(),
            supplied: false,
            fresh_profile,
            activated: false,
        },
    );
    Ok(Answer::Ok)
}

/// `AddAndActivateConnection` for the network `meta` describes; `secret` is the password (NET.3).
/// Returns the new profile's path.
pub async fn add_and_activate(
    state: &mut State<'_>,
    meta: &RowMeta,
    secret: Option<&str>,
    hidden: bool,
) -> Result<String, Failure> {
    let uuid = random_uuid();
    let settings = settings::new_wifi(&meta.ssid, meta.security, secret, hidden, &uuid).map_err(|err| match err {
        settings::SettingsError::Unsupported => {
            Failure::Invalid("this kind of network is set up in Network settings".into())
        }
        settings::SettingsError::NeedsPassword => Failure::Invalid("the password is not usable".into()),
    })?;
    let ap = match &meta.ap {
        Some(ap) if !hidden => path(ap)?,
        _ => path("/")?,
    };
    let body = (&settings.sections, path(&meta.device)?, ap);
    let reply = nm::call(
        state.bus,
        model::MANAGER_PATH,
        model::MANAGER,
        "AddAndActivateConnection",
        &body,
    )
    .await
    .map_err(failure_of)?;
    let (profile, _active): (OwnedObjectPath, OwnedObjectPath) = reply
        .body()
        .deserialize()
        .map_err(|err| Failure::Failed(shorten(&err.to_string())))?;
    Ok(profile.to_string())
}

async fn disconnect(state: &mut State<'_>, row: NetRowId) -> Result<Answer, Failure> {
    let meta = meta(state, row)?;
    nm::call(state.bus, &meta.device, model::DEVICE, "Disconnect", &())
        .await
        .map_err(failure_of)?;
    Ok(Answer::Ok)
}

async fn forget(state: &mut State<'_>, row: NetRowId) -> Result<Answer, Failure> {
    let meta = meta(state, row)?;
    let Some(profile) = meta.profile else {
        return Err(Failure::Gone);
    };
    nm::call(state.bus, &profile, model::PROFILE, "Delete", &())
        .await
        .map_err(failure_of)?;
    state.failures.remove(&meta.key);
    Ok(Answer::Ok)
}

/// The autoconnect switch: read the profile, set the flag, write the whole profile back.
///
/// **Spike 1 (05 §6, risk 1): `Update` may drop a system-owned password the dictionary omits**,
/// and `GetSettings` never returns one. Whether NetworkManager keeps it could not be checked
/// without the real daemon (row NB7 of the checklist), so the code is safe either way: for a
/// profile whose password NetworkManager owns, the secret is read with `GetSecrets` and put back
/// into the same `Update` (it lives in this function's frame only, never in a log or a reply). A
/// profile with no stored password (open, wired, agent-owned) has nothing to carry.
async fn set_autoconnect(
    state: &mut State<'_>,
    cache: &ObjectCache,
    row: NetRowId,
    on: bool,
) -> Result<Answer, Failure> {
    let meta = meta(state, row)?;
    let Some(profile) = meta.profile else {
        return Err(Failure::Gone);
    };
    let reply = nm::call(state.bus, &profile, model::PROFILE, "GetSettings", &())
        .await
        .map_err(failure_of)?;
    let dict: Dict = reply
        .body()
        .deserialize()
        .map_err(|err| Failure::Failed(shorten(&err.to_string())))?;
    let mut dict = settings::with_autoconnect(dict, on);
    if let Some(setting) = settings::secret_setting(&dict) {
        match nm::call(state.bus, &profile, model::PROFILE, "GetSecrets", &(setting,)).await {
            Ok(reply) => {
                let secrets: Dict = reply.body().deserialize().unwrap_or_default();
                settings::merge_secrets(&mut dict, secrets);
            }
            // Refused or failed: the profile is written without it, which is right when
            // NetworkManager keeps secrets across an update, and the best that can be done
            // when it does not.
            Err(err) => tracing::debug!("network: GetSecrets before an update: {err}"),
        }
    }
    let unsaved = cache
        .property(&profile, model::PROFILE, "Unsaved")
        .and_then(|value| bool::try_from(value.try_clone().ok()?).ok())
        .unwrap_or(false);
    let method = if unsaved { "UpdateUnsaved" } else { "Update" };
    nm::call(state.bus, &profile, model::PROFILE, method, &(&dict,))
        .await
        .map_err(failure_of)?;
    state.refresh_profile(&profile).await;
    state.republish(cache);
    Ok(Answer::Ok)
}
