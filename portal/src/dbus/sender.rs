//! Only the frontend may call the portal.
//!
//! xdg-desktop-portal checks what applications ask for (the app id, the options it forwards)
//! and replaces restore tokens with the restore data it stored. A host process that called the
//! backend directly would skip all of that: it could hand SelectSources forged restore data and
//! capture the screen without the picker. So every method of the portal interfaces and of the
//! Request and Session objects checks that its caller is the current owner of
//! `org.freedesktop.portal.Desktop`. Property reads (the frontend's `GetAll`) are not checked.
//!
//! This is defence in depth, not a sandbox: a process of the same user can still claim the
//! frontend's name while no frontend runs.
//!
//! The owner is also what tells the portal that the frontend went away ([`FrontendWatch`]): its
//! sessions can never be closed after that, so the portal closes them itself.

use futures_util::StreamExt;
use tokio::sync::watch;
use zbus::message::Header;
use zbus::names::{BusName, OwnedUniqueName};
use zbus::{Connection, fdo};

/// The frontend's bus name.
pub const FRONTEND: &str = "org.freedesktop.portal.Desktop";

/// Checks the caller of a method against the frontend's current owner. Cheap to clone: every
/// Request and Session object holds one.
#[derive(Clone, Debug)]
pub struct SenderCheck {
    /// The frontend's current unique name, `None` while it has none; no receiver at all when any
    /// sender is allowed (`--allow-any-sender`).
    owner: Option<watch::Receiver<Option<OwnedUniqueName>>>,
}

impl SenderCheck {
    /// Accepts every caller: `--allow-any-sender`, for tests on a private bus without a frontend.
    pub fn any() -> Self {
        SenderCheck { owner: None }
    }

    /// Follows the owner of [`FRONTEND`] on `conn` from now on. The owner is looked up after the
    /// subscription to its changes exists, so no change goes unseen.
    pub async fn watch(conn: &Connection) -> zbus::Result<Self> {
        let bus = fdo::DBusProxy::new(conn).await?;
        let mut changes = bus.receive_name_owner_changed_with_args(&[(0, FRONTEND)]).await?;
        let owner = match bus.get_name_owner(BusName::from_static_str(FRONTEND)?).await {
            Ok(owner) => Some(owner),
            Err(fdo::Error::NameHasNoOwner(_)) => None,
            Err(err) => return Err(err.into()),
        };
        match &owner {
            Some(owner) => tracing::debug!("the frontend is {owner}"),
            None => tracing::debug!("no frontend is running"),
        }
        let (tx, rx) = watch::channel(owner);
        tokio::spawn(async move {
            // Ends with the connection.
            while let Some(change) = changes.next().await {
                let Ok(args) = change.args() else {
                    continue;
                };
                let owner = args
                    .new_owner()
                    .as_ref()
                    .map(|name| OwnedUniqueName::from(name.to_owned()));
                match &owner {
                    Some(owner) => tracing::debug!("the frontend is now {owner}"),
                    None => tracing::debug!("the frontend went away"),
                }
                tx.send_replace(owner);
            }
        });
        Ok(SenderCheck { owner: Some(rx) })
    }

    /// Whether every caller is accepted (`--allow-any-sender`).
    pub fn allows_any(&self) -> bool {
        self.owner.is_none()
    }

    /// Follows the frontend from now on, to hear when it goes away.
    pub fn watch_frontend(&self) -> FrontendWatch {
        let mut owner = self.owner.clone();
        let last = owner.as_mut().and_then(|owner| owner.borrow_and_update().clone());
        FrontendWatch { owner, last }
    }

    /// Fails with `AccessDenied` unless the call `hdr` comes from the frontend (or any sender is
    /// allowed).
    pub fn check(&self, hdr: &Header<'_>) -> fdo::Result<()> {
        let Some(owner) = &self.owner else {
            return Ok(());
        };
        let sender = hdr.sender();
        let allowed = match (sender, owner.borrow().as_ref()) {
            (Some(sender), Some(owner)) => *sender == *owner,
            _ => false,
        };
        if allowed {
            return Ok(());
        }
        let sender = sender.map_or("(unknown)".into(), |sender| sender.to_string());
        let member = hdr.member().map_or("(unknown)".into(), |member| member.to_string());
        tracing::warn!(sender, member, "refusing a call that does not come from {FRONTEND}");
        Err(fdo::Error::AccessDenied(format!(
            "only {FRONTEND} may call xdg-desktop-portal-skarn"
        )))
    }
}

/// Hears when the frontend goes away: its process ended (a crash, or systemd restarting it) or
/// another process took its name over.
#[derive(Debug)]
pub struct FrontendWatch {
    /// The frontend's owner; none when any sender is allowed, or once the connection ended.
    owner: Option<watch::Receiver<Option<OwnedUniqueName>>>,
    /// The frontend last seen.
    last: Option<OwnedUniqueName>,
}

impl FrontendWatch {
    /// Resolves with the unique name of the frontend that went away, once its name has no owner
    /// or another one. Never resolves when any sender is allowed. Cancel-safe.
    pub async fn gone(&mut self) -> OwnedUniqueName {
        loop {
            let Some(owner) = &mut self.owner else {
                return std::future::pending().await;
            };
            if owner.changed().await.is_err() {
                // The connection ended, which ends the portal as well.
                self.owner = None;
                continue;
            }
            let now = owner.borrow_and_update().clone();
            match std::mem::replace(&mut self.last, now) {
                Some(gone) if self.last.as_ref() != Some(&gone) => return gone,
                _ => {}
            }
        }
    }
}
