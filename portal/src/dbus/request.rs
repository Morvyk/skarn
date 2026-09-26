//! Request objects: one per pending method call that has a `handle`.
//!
//! For each such call the frontend creates its proxy of `org.freedesktop.impl.portal.Request` at
//! the path `handle`, and calls `Close` on it when the application closes its request or goes
//! away. A backend without an object there answers that Close with `UnknownObject`, which the
//! frontend hands back to the application while its own request stays exported. So every
//! method with a `handle` exports a [`RequestObject`] there first, through
//! [`PortalCore::export_request`], and removes it when it returns. Both go through the portal's
//! object tree (`dbus::tree`), which leaves a request the frontend nested below this one in place.
//!
//! `Close` cancels the request: the method notices through its [`RequestGuard`], undoes what it
//! started (a picker, a chooser process, casts) and answers `(1, {})`, which the frontend
//! discards because its request is gone.
//!
//! One race remains. zbus looks the object up before it spawns the method's task, so a `Close`
//! that arrives together with the call, before the task ran, still finds no object. The frontend
//! only sends `Close` later, when the application or the user acts, and the other backends share
//! the race.

use std::sync::Arc;

use tokio_util::sync::CancellationToken;
use zbus::message::Header;
use zbus::names::OwnedUniqueName;
use zbus::zvariant::{ObjectPath, OwnedObjectPath};
use zbus::{fdo, interface};

use super::sender::SenderCheck;
use super::tree::ObjectTree;
use super::{PORTAL_PATH, PortalCore};

/// The D-Bus name of the Request interface.
pub const INTERFACE: &str = "org.freedesktop.impl.portal.Request";

/// The object at a request's `handle`.
pub struct RequestObject {
    cancel: CancellationToken,
    sender: SenderCheck,
}

#[interface(name = "org.freedesktop.impl.portal.Request")]
impl RequestObject {
    /// Cancels the request. The method that owns it removes this object when it returns.
    async fn close(&self, #[zbus(header)] hdr: Header<'_>) -> fdo::Result<()> {
        self.sender.check(&hdr)?;
        if let Some(path) = hdr.path() {
            tracing::debug!(handle = %path, "the request was closed");
        }
        self.cancel.cancel();
        Ok(())
    }
}

/// A method's hold on its Request object: the object lives until [`RequestGuard::finish`], or
/// until the guard is dropped (a method that returned early), and the guard tells the method
/// when the request was closed.
pub struct RequestGuard {
    objects: Arc<ObjectTree>,
    /// `None` once the object is removed.
    path: Option<OwnedObjectPath>,
    cancel: CancellationToken,
}

impl RequestGuard {
    /// The request's cancellation: cancelled by `Request.Close`, and by the closing of the
    /// session the request belongs to.
    pub fn token(&self) -> &CancellationToken {
        &self.cancel
    }

    /// Whether the request was closed.
    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    /// Resolves once the request is closed.
    pub async fn cancelled(&self) {
        self.cancel.cancelled().await;
    }

    /// Runs `work` until it finishes, or until the request is closed first: then `work` is
    /// dropped and the result is `None`. The method undoes what `work` had started and answers
    /// `(1, {})`.
    pub async fn run<F: Future>(&self, work: F) -> Option<F::Output> {
        tokio::select! {
            biased;
            () = self.cancel.cancelled() => None,
            output = work => Some(output),
        }
    }

    /// Removes the Request object. Methods call this right before they return their answer.
    pub async fn finish(mut self) {
        if let Some(path) = self.path.take() {
            remove(&self.objects, &path).await;
        }
    }
}

impl Drop for RequestGuard {
    fn drop(&mut self) {
        // A method that returned (or failed) without `finish`: remove the object anyway.
        let Some(path) = self.path.take() else {
            return;
        };
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let objects = self.objects.clone();
            runtime.spawn(async move { remove(&objects, &path).await });
        }
    }
}

async fn remove(objects: &ObjectTree, path: &ObjectPath<'_>) {
    if let Err(err) = objects.remove::<RequestObject>(path).await {
        tracing::debug!(handle = %path, "the request object was already gone: {err}");
    }
}

/// The unique name of the application a request `handle` names. The frontend names requests
/// `…/request/SENDER/TOKEN` as it names sessions ([`super::session::application_of`]): SENDER
/// is the application's unique name without the colon, with `_` for `.`.
pub fn application_of(handle: &str) -> Option<OwnedUniqueName> {
    let sender = handle
        .strip_prefix(PORTAL_PATH)?
        .strip_prefix("/request/")?
        .split('/')
        .next()?;
    OwnedUniqueName::try_from(format!(":{}", sender.replace('_', "."))).ok()
}

impl PortalCore {
    /// Exports the Request object at `handle` for a method call. Every method with a `handle`
    /// calls this as its first `await`, before anything that could take long. With `session`,
    /// the request is also cancelled when that session closes.
    ///
    /// Fails with a D-Bus error when an object already exists at `handle`: the frontend makes a
    /// fresh handle for every call, so this is a malformed call.
    pub async fn export_request(&self, handle: &ObjectPath<'_>, session: Option<&str>) -> fdo::Result<RequestGuard> {
        let cancel = match session.and_then(|key| self.sessions().token(key)) {
            Some(session) => session.child_token(),
            None => CancellationToken::new(),
        };
        let object = RequestObject {
            cancel: cancel.clone(),
            sender: self.sender_check().clone(),
        };
        let exported = self.objects.serve(handle, object).await?;
        if !exported {
            tracing::warn!(%handle, "a request already exists at this handle");
            return Err(fdo::Error::InvalidArgs(format!("a request already exists at {handle}")));
        }
        Ok(RequestGuard {
            objects: self.objects.clone(),
            path: Some(handle.to_owned().into()),
            cancel,
        })
    }
}
