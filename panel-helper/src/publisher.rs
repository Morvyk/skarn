//! Batching and coalescing of what the services publish (01 §5.2, §7.2).
//!
//! Services call [`Publisher::upsert`], [`Publisher::remove`], [`Publisher::event`],
//! [`Publisher::snapshot`] and [`Publisher::status`] as often as their sources change; nothing is
//! sent at once. The publisher keeps, per domain, the last operation on each object (the last
//! `Upsert` of an object wins, a `Remove` cancels it), and flushes a batch when the tick that began
//! with the first change ends ([`TICK`]) and the link's writer has room. A batch is: the services'
//! new states, images, then per domain its snapshot or its upserts, then removes, then events,
//! then `Done { seq }`, then the replies (after the objects they may refer to). While the writer
//! waits for Skarn to read, changes keep coalescing, so a burst of 10 000 changes becomes a few
//! batches of the final states and a slow Skarn slows the helper instead of growing its memory.
//!
//! Audio nodes change at the speed of a volume drag: their domain flushes at most every
//! [`AUDIO_TICK`] (≤ 30 Hz). With nothing to send the publisher has no timer at all: an idle helper
//! sends nothing (01 §10).

use std::collections::{BTreeMap, HashMap};
use std::os::fd::OwnedFd;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use skarn_panel_proto::Outgoing;
use skarn_panel_proto::panel::{
    Answer, Domain, Event, Failure, ImageDef, ImageId, Object, ObjectRef, ReqId, Service, ServiceState, ToSkarn,
};
use tokio::sync::{Notify, mpsc};
use tokio::time::Instant;

/// How long changes gather before a batch goes out (one frame at 60 Hz).
pub const TICK: Duration = Duration::from_millis(16);

/// The shortest interval between two batches carrying audio objects.
pub const AUDIO_TICK: Duration = Duration::from_millis(33);

/// A handle the services publish through. Cheap to clone; every clone feeds the same batches.
#[derive(Clone)]
pub struct Publisher {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for Publisher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Publisher").finish_non_exhaustive()
    }
}

struct Inner {
    state: Mutex<State>,
    changed: Notify,
}

/// What an object is known by within its domain: its removable reference, or, for a singleton
/// (`Favourites`, `Prefs`, `Stats`, ...), its kind.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Key {
    Ref(ObjectRef),
    Singleton(&'static str),
}

fn key(object: &Object) -> Key {
    match object {
        Object::App(app) => Key::Ref(ObjectRef::App(app.id.clone())),
        Object::TrayItem(item) => Key::Ref(ObjectRef::TrayItem(item.id)),
        Object::Notification(notification) => Key::Ref(ObjectRef::Notification(notification.id)),
        Object::AudioNode(node) => Key::Ref(ObjectRef::AudioNode(node.id)),
        Object::AudioDevice(device) => Key::Ref(ObjectRef::AudioDevice(device.id)),
        Object::Player(player) => Key::Ref(ObjectRef::Player(player.id)),
        Object::ClipEntry(entry) => Key::Ref(ObjectRef::ClipEntry(entry.id)),
        Object::Wallpaper(item) => Key::Ref(ObjectRef::Wallpaper(item.id)),
        Object::Favourites(_) => Key::Singleton("favourites"),
        Object::Prefs(_) => Key::Singleton("prefs"),
        Object::AudioDefaults(_) => Key::Singleton("audio-defaults"),
        Object::Stats(_) => Key::Singleton("stats"),
        Object::Weather(_) => Key::Singleton("weather"),
        Object::WallpaperFolder(_) => Key::Singleton("wallpaper-folder"),
        Object::PowerCaps(_) => Key::Singleton("power-caps"),
        Object::NetStatus(_) => Key::Singleton("net-status"),
        Object::NetDevice(device) => Key::Ref(ObjectRef::NetDevice(device.id)),
        Object::NetRow(row) => Key::Ref(ObjectRef::NetRow(row.id)),
        Object::NetPrompt(prompt) => Key::Ref(ObjectRef::NetPrompt(prompt.id)),
        Object::BtStatus(_) => Key::Singleton("bt-status"),
        Object::BtAdapter(adapter) => Key::Ref(ObjectRef::BtAdapter(adapter.id)),
        Object::BtDevice(device) => Key::Ref(ObjectRef::BtDevice(device.id)),
        Object::BtPrompt(prompt) => Key::Ref(ObjectRef::BtPrompt(prompt.id)),
        Object::Batteries(_) => Key::Singleton("batteries"),
    }
}

/// The pending operations of one domain, in the order the objects first changed.
#[derive(Default)]
struct DomainBatch {
    /// A snapshot opens the batch: the objects below are the domain's whole content.
    snapshot: bool,
    order: Vec<Key>,
    ops: HashMap<Key, Op>,
}

enum Op {
    // Boxed: objects run to hundreds of bytes, references to a few words.
    Upsert(Box<Object>),
    Remove(ObjectRef),
}

impl DomainBatch {
    fn set(&mut self, key: Key, op: Op) {
        if self.ops.insert(key.clone(), op).is_none() {
            self.order.push(key);
        }
    }

    fn is_empty(&self) -> bool {
        !self.snapshot && self.ops.is_empty()
    }
}

#[derive(Default)]
struct State {
    /// The latest state of each service that changed, in the order they first changed.
    statuses: Vec<(Service, ServiceState)>,
    /// Images and `ImageGone`s, in order: before every object that may refer to them.
    images: Vec<Outgoing<ToSkarn>>,
    domains: BTreeMap<Domain, DomainBatch>,
    events: Vec<Event>,
    /// Replies and clipboard wants, after the batch.
    after: Vec<Outgoing<ToSkarn>>,
    /// `Done`'s last `seq` (strictly increasing, from 1).
    seq: u64,
    /// When audio objects last went out.
    last_audio: Option<Instant>,
}

impl State {
    fn is_empty(&self) -> bool {
        self.statuses.is_empty()
            && self.images.is_empty()
            && self.events.is_empty()
            && self.after.is_empty()
            && self.domains.values().all(DomainBatch::is_empty)
    }

    /// Takes what may go out at `now`: everything but audio objects within [`AUDIO_TICK`] of the
    /// last ones. Returns the messages and, when something was held back, when to come back.
    fn take(&mut self, now: Instant) -> (Vec<Outgoing<ToSkarn>>, Option<Instant>) {
        let mut out: Vec<Outgoing<ToSkarn>> = Vec::new();
        let mut batch = false;
        for (service, state) in self.statuses.drain(..) {
            out.push(Outgoing::new(ToSkarn::Status { service, state }));
            batch = true;
        }
        out.append(&mut self.images);

        let mut again = None;
        let audio_ready = self.last_audio.is_none_or(|last| now >= last + AUDIO_TICK);
        let mut removes = Vec::new();
        let domains = std::mem::take(&mut self.domains);
        for (domain, mut pending) in domains {
            if pending.is_empty() {
                continue;
            }
            if domain == Domain::Audio {
                if !audio_ready {
                    again = self.last_audio.map(|last| last + AUDIO_TICK);
                    self.domains.insert(domain, pending);
                    continue;
                }
                self.last_audio = Some(now);
            }
            batch = true;
            if pending.snapshot {
                out.push(Outgoing::new(ToSkarn::Snapshot { domain }));
            }
            for key in pending.order.drain(..) {
                match pending.ops.remove(&key) {
                    Some(Op::Upsert(object)) => out.push(Outgoing::new(ToSkarn::Upsert(*object))),
                    Some(Op::Remove(reference)) => removes.push(Outgoing::new(ToSkarn::Remove(reference))),
                    None => {}
                }
            }
        }
        out.append(&mut removes);
        for event in self.events.drain(..) {
            out.push(Outgoing::new(ToSkarn::Event(event)));
            batch = true;
        }
        if batch {
            self.seq += 1;
            out.push(Outgoing::new(ToSkarn::Done { seq: self.seq }));
        }
        out.append(&mut self.after);
        (out, again)
    }
}

impl Publisher {
    /// Starts the publisher's task on the current runtime, sending on `link` (the link's
    /// writer).
    pub fn start(link: mpsc::Sender<Outgoing<ToSkarn>>) -> Publisher {
        let publisher = Publisher {
            inner: Arc::new(Inner {
                state: Mutex::new(State::default()),
                changed: Notify::new(),
            }),
        };
        tokio::spawn(flush_loop(publisher.inner.clone(), link));
        publisher
    }

    fn change(&self, f: impl FnOnce(&mut State)) {
        f(&mut self.lock());
        self.inner.changed.notify_one();
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // A service that panicked while holding the lock left a state that is still consistent
        // (every change is one assignment), so the poison is ignored.
        self.inner.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Adds or replaces `object` whole.
    pub fn upsert(&self, object: Object) {
        let (domain, key) = (object.domain(), key(&object));
        self.change(|state| {
            state
                .domains
                .entry(domain)
                .or_default()
                .set(key, Op::Upsert(Box::new(object)))
        });
    }

    /// Removes an object. Within an open snapshot it is simply not part of the snapshot.
    pub fn remove(&self, reference: ObjectRef) {
        let domain = reference.domain();
        self.change(|state| {
            let pending = state.domains.entry(domain).or_default();
            if pending.snapshot {
                let key = Key::Ref(reference);
                pending.ops.remove(&key);
                pending.order.retain(|other| *other != key);
            } else {
                pending.set(Key::Ref(reference.clone()), Op::Remove(reference));
            }
        });
    }

    /// Replaces `domain` whole with `objects` (01 §5.2): whatever was pending for it is dropped,
    /// and Skarn removes every object not among these at the batch's `Done`. An empty snapshot
    /// empties the domain.
    pub fn snapshot(&self, domain: Domain, objects: impl IntoIterator<Item = Object>) {
        self.change(|state| {
            let mut pending = DomainBatch {
                snapshot: true,
                ..DomainBatch::default()
            };
            for object in objects {
                debug_assert_eq!(object.domain(), domain, "an object of another domain in a snapshot");
                pending.set(key(&object), Op::Upsert(Box::new(object)));
            }
            state.domains.insert(domain, pending);
        });
    }

    /// A transient event, sent after the objects of its batch.
    pub fn event(&self, event: Event) {
        self.change(|state| state.events.push(event));
    }

    /// A service's new state; only the latest of each service goes out.
    pub fn status(&self, service: Service, new: ServiceState) {
        self.change(
            |state| match state.statuses.iter_mut().find(|(other, _)| *other == service) {
                Some((_, old)) => *old = new,
                None => state.statuses.push((service, new)),
            },
        );
    }

    /// An image and its sealed memfd, sent before the objects of its batch.
    pub fn image(&self, def: ImageDef, memfd: OwnedFd) {
        self.change(|state| {
            state.images.push(Outgoing {
                msg: ToSkarn::Image(def),
                fds: vec![memfd],
            })
        });
    }

    /// The helper cannot produce an image Skarn asked for again.
    pub fn image_gone(&self, id: ImageId) {
        self.change(|state| state.images.push(Outgoing::new(ToSkarn::ImageGone { id })));
    }

    /// The one reply to a request, after the batch (the objects it refers to come first).
    pub fn reply(&self, req: ReqId, result: Result<Answer, Failure>, fds: Vec<OwnedFd>) {
        self.change(|state| {
            state.after.push(Outgoing {
                msg: ToSkarn::Reply { req, result },
                fds,
            })
        });
    }

    /// The mime type the clipboard store wants of the selection offered with `serial`.
    pub fn clipboard_want(&self, serial: u64, mime_type: String) {
        self.change(|state| {
            state
                .after
                .push(Outgoing::new(ToSkarn::ClipboardWant { serial, mime_type }))
        });
    }
}

/// Waits for a change, lets the tick gather more, then sends what may go out, waiting for the
/// writer as long as it needs; changes made meanwhile join the next batch. Ends with the link.
async fn flush_loop(inner: Arc<Inner>, link: mpsc::Sender<Outgoing<ToSkarn>>) {
    let publisher = Publisher { inner };
    let mut at = None;
    loop {
        match at.take() {
            Some(at) => tokio::time::sleep_until(at).await,
            None => {
                publisher.inner.changed.notified().await;
                tokio::time::sleep(TICK).await;
            }
        }
        // Wait for room before taking the state, so everything that changes while Skarn is busy
        // coalesces into this batch.
        let Ok(permit) = link.reserve().await else {
            return;
        };
        let (messages, again) = publisher.lock().take(Instant::now());
        at = again;
        let mut messages = messages.into_iter();
        let Some(first) = messages.next() else {
            continue;
        };
        permit.send(first);
        for message in messages {
            if link.send(message).await.is_err() {
                return;
            }
        }
        // More may have changed while the batch went out: the stored permit of `notify_one`
        // brings the loop straight back.
        if at.is_none() && !publisher.lock().is_empty() {
            publisher.inner.changed.notify_one();
        }
    }
}

#[cfg(test)]
mod tests {
    use skarn_panel_proto::panel::{Prefs, WallpaperId, WallpaperItem};

    use super::*;

    fn wallpaper(id: u64, mtime: i64) -> Object {
        Object::Wallpaper(WallpaperItem {
            id: WallpaperId(id),
            path: format!("/w/{id}.png"),
            rel_path: format!("{id}.png"),
            mtime_unix_s: mtime,
            thumb: None,
        })
    }

    fn kinds(messages: &[Outgoing<ToSkarn>]) -> Vec<String> {
        messages
            .iter()
            .map(|message| match &message.msg {
                ToSkarn::Upsert(Object::Wallpaper(item)) => format!("upsert {}@{}", item.id.0, item.mtime_unix_s),
                ToSkarn::Remove(ObjectRef::Wallpaper(id)) => format!("remove {}", id.0),
                ToSkarn::Snapshot { domain } => format!("snapshot {domain:?}"),
                ToSkarn::Done { seq } => format!("done {seq}"),
                ToSkarn::Status { service, state } => format!("status {service:?} {state:?}"),
                ToSkarn::Reply { req, .. } => format!("reply {}", req.0),
                ToSkarn::ImageGone { .. } => "image-gone".into(),
                ToSkarn::Event(Event::LockRequested) => "event lock".into(),
                other => format!("{other:?}"),
            })
            .collect()
    }

    /// A publisher whose state is taken by hand: no task, no link.
    fn detached() -> Publisher {
        Publisher {
            inner: Arc::new(Inner {
                state: Mutex::new(State::default()),
                changed: Notify::new(),
            }),
        }
    }

    fn take(publisher: &Publisher) -> Vec<String> {
        kinds(&publisher.lock().take(Instant::now()).0)
    }

    #[tokio::test]
    async fn the_last_operation_on_an_object_wins() {
        let publisher = detached();
        publisher.upsert(wallpaper(1, 1));
        publisher.upsert(wallpaper(2, 1));
        publisher.upsert(wallpaper(1, 2));
        publisher.remove(ObjectRef::Wallpaper(WallpaperId(2)));
        publisher.remove(ObjectRef::Wallpaper(WallpaperId(3)));
        publisher.upsert(wallpaper(3, 5));
        assert_eq!(take(&publisher), ["upsert 1@2", "upsert 3@5", "remove 2", "done 1"]);
        assert!(
            take(&publisher).is_empty(),
            "nothing is left, and no empty Done is sent"
        );
    }

    #[tokio::test]
    async fn a_snapshot_replaces_what_was_pending_for_its_domain() {
        let publisher = detached();
        publisher.upsert(wallpaper(1, 1));
        publisher.remove(ObjectRef::Wallpaper(WallpaperId(9)));
        publisher.snapshot(Domain::Wallpapers, [wallpaper(2, 1), wallpaper(3, 1)]);
        publisher.upsert(wallpaper(4, 1));
        publisher.remove(ObjectRef::Wallpaper(WallpaperId(3)));
        publisher.event(Event::LockRequested);
        assert_eq!(
            take(&publisher),
            [
                "snapshot Wallpapers",
                "upsert 2@1",
                "upsert 4@1",
                "event lock",
                "done 1"
            ]
        );
        publisher.snapshot(Domain::Wallpapers, []);
        assert_eq!(take(&publisher), ["snapshot Wallpapers", "done 2"]);
    }

    #[tokio::test]
    async fn statuses_and_images_lead_and_replies_follow_the_batch() {
        let publisher = detached();
        publisher.reply(ReqId(7), Ok(Answer::Ok), Vec::new());
        publisher.upsert(wallpaper(1, 1));
        publisher.image_gone(ImageId([1; 16]));
        publisher.status(Service::Wallpapers, ServiceState::Starting);
        publisher.status(Service::Apps, ServiceState::Starting);
        publisher.status(Service::Wallpapers, ServiceState::Ready);
        publisher.upsert(Object::Prefs(Prefs::default()));
        publisher.upsert(Object::Prefs(Prefs {
            dnd: true,
            wallpaper: None,
            launcher_size: None,
            pinned: Vec::new(),
        }));
        let taken = publisher.lock().take(Instant::now()).0;
        assert_eq!(
            kinds(&taken)[..4],
            [
                "status Wallpapers Ready",
                "status Apps Starting",
                "image-gone",
                "Upsert(Prefs(Prefs { dnd: true, wallpaper: None, launcher_size: None, pinned: [] }))"
            ]
        );
        assert_eq!(kinds(&taken)[4..], ["upsert 1@1", "done 1", "reply 7"]);
    }

    #[tokio::test(start_paused = true)]
    async fn audio_objects_go_out_at_most_every_audio_tick() {
        use skarn_panel_proto::panel::{AudioDefaults, NodeId};
        let publisher = detached();
        let defaults = |sink: u64| {
            Object::AudioDefaults(AudioDefaults {
                sink: Some(NodeId(sink)),
                source: None,
            })
        };
        let t0 = Instant::now();
        publisher.upsert(defaults(1));
        let (out, again) = publisher.lock().take(t0);
        assert_eq!(out.len(), 2, "the audio object and Done");
        assert_eq!(again, None);
        publisher.upsert(defaults(2));
        publisher.upsert(wallpaper(1, 1));
        let (out, again) = publisher.lock().take(t0 + Duration::from_millis(16));
        assert_eq!(kinds(&out), ["upsert 1@1", "done 2"], "audio waits, the rest does not");
        assert_eq!(again, Some(t0 + AUDIO_TICK));
        let (out, again) = publisher.lock().take(t0 + AUDIO_TICK);
        assert_eq!(out.len(), 2);
        assert_eq!(again, None);
    }
}
