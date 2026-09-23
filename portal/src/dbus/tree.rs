//! The Request and Session objects, and the nodes that lead to them.
//!
//! The frontend names them `…/request/SENDER/TOKEN` and `…/session/SENDER/TOKEN`, and puts a
//! path below a taken one when an application reuses a token: a second pending request without
//! `handle_token` becomes `…/request/SENDER/t/RANDOM`, a session token reused while its session
//! is open `…/session/SENDER/TOKEN/RANDOM`. zbus's object server makes the nodes on the way to an
//! object, but when an object's last interface goes, it drops the object's node together with
//! every node below it, live objects included; and it never drops the nodes on the way, so every
//! application that ever called the portal would leave its SENDER nodes behind.
//!
//! So Request and Session objects are served and removed through the [`ObjectTree`], which knows
//! where the live ones are. Before an object with live objects below it goes, its node gets a
//! [`Placeholder`], which holds the node up. After an object went, the highest node on the way
//! to it that has nothing live left at or below it is dropped, by serving a placeholder there
//! and removing it again, which is how zbus drops a node. Nodes at and above [`PORTAL_PATH`],
//! where the portal interfaces are, are never dropped.

use std::collections::BTreeMap;

use tokio::sync::Mutex;
use zbus::object_server::Interface;
use zbus::zvariant::ObjectPath;
use zbus::{Connection, interface};

use super::PORTAL_PATH;

/// Holds up a node that has live objects below it but none of its own; an interface without
/// members.
struct Placeholder;

#[interface(name = "org.freedesktop.impl.portal.desktop.skarn.Placeholder")]
impl Placeholder {}

/// The live Request and Session objects of the portal's connection.
pub struct ObjectTree {
    conn: Connection,
    /// How many live objects there are at each path (a Request and a Session could share one).
    /// Locked across the object server's calls, so that no node is dropped while an object is
    /// being served below it.
    live: Mutex<BTreeMap<String, usize>>,
}

impl ObjectTree {
    /// The objects of `conn`'s object server, of which none are live yet.
    pub fn new(conn: Connection) -> Self {
        ObjectTree {
            conn,
            live: Mutex::new(BTreeMap::new()),
        }
    }

    /// Serves `object` at `path`. False, and nothing served, when an object of its interface is
    /// there already.
    pub async fn serve<I: Interface>(&self, path: &ObjectPath<'_>, object: I) -> zbus::Result<bool> {
        let mut live = self.live.lock().await;
        let served = self.conn.object_server().at(path, object).await?;
        if served {
            *live.entry(path.to_string()).or_default() += 1;
        }
        Ok(served)
    }

    /// Removes the `I` object at `path`, leaving the objects below it in place, and drops the
    /// nodes on the way to it that lead to nothing live any more. Fails when there is no such
    /// object.
    pub async fn remove<I: Interface>(&self, path: &ObjectPath<'_>) -> zbus::Result<()> {
        let mut live = self.live.lock().await;
        let server = self.conn.object_server();
        if live_below(&live, path) {
            if let Err(err) = server.at(path, Placeholder).await {
                tracing::warn!(%path, "cannot hold the node up for the objects below it: {err}");
            }
        }
        let removed = server.remove::<I, _>(path).await;
        if removed.is_ok()
            && let Some(count) = live.get_mut(path.as_str())
        {
            *count -= 1;
            if *count == 0 {
                live.remove(path.as_str());
            }
        }
        if let Some(node) = prunable(&live, path) {
            // Once the placeholder goes again, the node has only zbus's standard interfaces left,
            // which is when zbus drops it, with everything below it.
            let pruned = match server.at(node, Placeholder).await {
                Ok(_) => server.remove::<Placeholder, _>(node).await.map(|_| ()),
                Err(err) => Err(err),
            };
            if let Err(err) = pruned {
                tracing::debug!(node, "cannot drop the node: {err}");
            }
        }
        removed.map(|_| ())
    }
}

/// Whether a live object is at a path below `node`.
fn live_below(live: &BTreeMap<String, usize>, node: &str) -> bool {
    let prefix = format!("{node}/");
    // The paths below `node` sort right from `prefix` on.
    live.range(prefix.clone()..)
        .next()
        .is_some_and(|(path, _)| path.starts_with(&prefix))
}

/// The highest node on the way to `path`, `path` included, with no live object at or below it:
/// none when every one leads to a live object, and never [`PORTAL_PATH`] or a node above it.
fn prunable<'p>(live: &BTreeMap<String, usize>, path: &'p str) -> Option<&'p str> {
    let above = path.match_indices('/').skip(1).map(|(end, _)| &path[..end]);
    above
        .chain(std::iter::once(path))
        .filter(|node| *node != PORTAL_PATH && !PORTAL_PATH.starts_with(&format!("{node}/")))
        .find(|node| !live.contains_key(*node) && !live_below(live, node))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn live(paths: &[&str]) -> BTreeMap<String, usize> {
        paths.iter().map(|path| (path.to_string(), 1)).collect()
    }

    #[test]
    fn objects_below_a_node_are_found_among_their_neighbours() {
        let live = live(&["/a/b", "/a/b-c", "/a/bc/d", "/a/c/d"]);
        assert!(live_below(&live, "/a"));
        assert!(!live_below(&live, "/a/b"), "/a/b-c and /a/bc are not below /a/b");
        assert!(live_below(&live, "/a/bc"));
        assert!(live_below(&live, "/a/c"));
        assert!(!live_below(&live, "/a/c/d"));
    }

    #[test]
    fn the_highest_node_leading_to_nothing_live_is_dropped() {
        let requests = format!("{PORTAL_PATH}/request");
        let request = |rest: &str| format!("{requests}/{rest}");
        // Nothing left: the whole branch below the portal's path.
        let path = request("1_42/t");
        assert_eq!(prunable(&live(&[]), &path), Some(&*requests));
        // Another application's request keeps …/request.
        let other = request("1_7/t");
        assert_eq!(prunable(&live(&[&other]), &path), Some(&*request("1_42")));
        // Another request of the same application keeps its node.
        let sibling = request("1_42/u");
        assert_eq!(prunable(&live(&[&sibling]), &path), Some(&*path));
        // A request below keeps the path itself.
        let nested = request("1_42/t/xyz");
        assert_eq!(prunable(&live(&[&nested]), &path), None);
        // A node outside the portal's path goes up to its top.
        assert_eq!(prunable(&live(&[]), "/r/1"), Some("/r"));
        // The portal's path and those above it stay.
        assert_eq!(prunable(&live(&[]), PORTAL_PATH), None);
    }
}
