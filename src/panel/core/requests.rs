//! Requests to the panel helper and their replies (01 §5.3), and the latest-wins controls (01
//! §5.4).
//!
//! Every request gets exactly one reply: the helper's, or a failure Skarn makes itself when the
//! request's deadline passed ([`Failure::Timeout`]) or the helper went away
//! ([`Failure::HelperGone`]). A reply after its deadline is dropped quietly; a reply to an id that
//! was never sent is a protocol error. Three timeouts in a row with nothing heard from the helper
//! in between mean it hangs.
//!
//! [`Controls`] is the one latest-wins coalescer of the panel (contract A2): a slider sends one
//! request per key at a time, the value that came in while it was in flight replaces the pending
//! one and goes out with the reply, so the helper sees at most one change per round trip and the
//! final value always lands.

use std::{
    collections::{BTreeMap, VecDeque},
    time::{Duration, Instant},
};

use skarn_panel_proto::panel::{AppId, ClipId, ItemId, NodeId, PlayerId, Req, ReqId};

/// A request's deadline when [`deadline`] names no other.
pub const DEFAULT_DEADLINE: Duration = Duration::from_secs(5);
/// How many timeouts in a row, with nothing heard in between, mean the helper hangs.
pub const HANG_TIMEOUTS: u32 = 3;
/// How many expired ids are remembered, to drop their late replies quietly.
const EXPIRED_KEPT: usize = 4096;

/// How long the helper has to answer `req` (01 §5.3's table).
pub fn deadline(req: &Req) -> Duration {
    match req {
        Req::MenuOpen { .. } | Req::MenuEvent { .. } => Duration::from_secs(2),
        Req::Calc { .. } => Duration::from_secs(3),
        Req::WallpaperDecode { .. } => Duration::from_secs(20),
        Req::WallpaperThumbs { .. } => Duration::from_secs(30),
        Req::Power { .. } => Duration::from_secs(120),
        // Airplane mode is one write to rfkill (05 §2.2.3).
        Req::NetSetAirplane { .. } => Duration::from_secs(2),
        Req::DbusActivate { .. } => Duration::from_secs(10),
        _ => DEFAULT_DEADLINE,
    }
}

/// Where a reply goes (01 §2.6). The UI areas add variants as they need them (append-only).
#[derive(Clone, Debug, PartialEq)]
pub enum ReplyTarget {
    /// Nobody waits for it.
    None,
    Menu {
        item: ItemId,
        popup: u64,
    },
    Calc {
        generation: u64,
    },
    ClipboardRestore {
        entry: ClipId,
    },
    /// The IPC's clipboard methods wait for the helper (`src/ipc/clipboard.rs`).
    IpcClipboard {
        job: crate::ipc::JobId,
    },
    Wallpaper {
        output: String,
        generation: u64,
    },
    WallpaperThumbs,
    /// A control's request: the reply frees its slot and goes nowhere else.
    Control(ControlKey),
    Power,
    DbusLaunch {
        app: AppId,
        action: Option<String>,
    },
    /// A request of the Network component (05 §2.2.3): its refusal (`Denied`, `Busy`, `Gone`) is
    /// reported to it as a [`PanelEvent::Reply`](super::PanelEvent).
    Network,
    /// A request of the Bluetooth component.
    Bluetooth,
}

/// A request waiting for its reply.
#[derive(Clone, Debug)]
struct Pending {
    target: ReplyTarget,
    deadline: Instant,
}

/// What a reply's id names.
#[derive(Clone, Debug, PartialEq)]
pub enum Answered {
    /// A pending request's target: the reply is its.
    Pending(ReplyTarget),
    /// A request whose deadline passed: the reply is dropped.
    Late,
    /// An id Skarn never sent (or that was answered already): a protocol error.
    Unknown,
}

/// The requests in flight.
#[derive(Debug)]
pub struct Requests {
    next: ReqId,
    pending: BTreeMap<ReqId, Pending>,
    expired: VecDeque<ReqId>,
    /// Timeouts since the helper last sent anything.
    timeouts_in_a_row: u32,
}

impl Default for Requests {
    fn default() -> Self {
        Requests {
            next: ReqId::FIRST,
            pending: BTreeMap::new(),
            expired: VecDeque::new(),
            timeouts_in_a_row: 0,
        }
    }
}

impl Requests {
    /// Records a request of `req` for `target`, sent at `now`: its id, the next unused one.
    pub fn insert(&mut self, req: &Req, target: ReplyTarget, now: Instant) -> ReqId {
        let mut id = self.next;
        while self.pending.contains_key(&id) {
            id = id.next();
        }
        self.next = id.next();
        self.expired.retain(|expired| *expired != id);
        self.pending.insert(
            id,
            Pending {
                target,
                deadline: now + deadline(req),
            },
        );
        id
    }

    /// The reply to `id` arrived.
    pub fn answer(&mut self, id: ReqId) -> Answered {
        if let Some(pending) = self.pending.remove(&id) {
            return Answered::Pending(pending.target);
        }
        match self.expired.iter().position(|expired| *expired == id) {
            Some(index) => {
                self.expired.remove(index);
                Answered::Late
            }
            None => Answered::Unknown,
        }
    }

    /// The helper sent something: it is alive, whatever timed out before.
    pub fn helper_spoke(&mut self) {
        self.timeouts_in_a_row = 0;
    }

    /// Takes the requests whose deadline passed by `now`, oldest id first, and whether the helper
    /// now counts as hung ([`HANG_TIMEOUTS`] in a row).
    pub fn expire(&mut self, now: Instant) -> (Vec<ReplyTarget>, bool) {
        let ids: Vec<ReqId> = self
            .pending
            .iter()
            .filter(|(_, pending)| pending.deadline <= now)
            .map(|(id, _)| *id)
            .collect();
        let mut targets = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(pending) = self.pending.remove(&id) {
                targets.push(pending.target);
                if self.expired.len() == EXPIRED_KEPT {
                    self.expired.pop_front();
                }
                self.expired.push_back(id);
                self.timeouts_in_a_row += 1;
            }
        }
        (targets, self.timeouts_in_a_row >= HANG_TIMEOUTS)
    }

    /// The helper went away: every pending request's target, to be told
    /// [`Failure::HelperGone`](skarn_panel_proto::panel::Failure::HelperGone). The next helper
    /// never sees their ids.
    pub fn take_all(&mut self) -> Vec<ReplyTarget> {
        self.expired.clear();
        self.timeouts_in_a_row = 0;
        std::mem::take(&mut self.pending)
            .into_values()
            .map(|pending| pending.target)
            .collect()
    }

    /// The earliest deadline, for the wake-up timer.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.pending.values().map(|pending| pending.deadline).min()
    }

    pub fn len(&self) -> usize {
        self.pending.len()
    }
}

// ---------------------------------------------------------------------------------------------
// Latest-wins controls (01 §5.4)
// ---------------------------------------------------------------------------------------------

/// What a control sets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ControlKey {
    Volume(NodeId),
    Seek(PlayerId),
    /// Reserved.
    Brightness,
}

/// A control's value.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ControlValue {
    /// `0.0..=1.5`, on the mixer's cubic scale.
    Volume(f32),
    SeekUs(i64),
}

/// How long after a release the control still shows its own value rather than the model's: the
/// helper's echo of the last value, or of an older one, must not make the slider jump back.
pub const ECHO_WINDOW: Duration = Duration::from_millis(250);
/// The shortest time between two seeks of one player while dragging: 10 per second.
pub const SEEK_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Clone, Debug, Default)]
struct Slot {
    /// The value to send when the slot is free.
    pending: Option<ControlValue>,
    /// The request in flight.
    in_flight: Option<ReqId>,
    /// The last value set: what the UI shows while the control is held.
    shown: Option<ControlValue>,
    held: bool,
    released_at: Option<Instant>,
    last_sent: Option<Instant>,
}

/// The latest-wins controls.
#[derive(Debug, Default)]
pub struct Controls {
    slots: BTreeMap<ControlKey, Slot>,
}

impl Controls {
    /// The UI set `key` to `value` (a pointer motion on a slider): held from now on.
    pub fn set(&mut self, key: ControlKey, value: ControlValue) {
        let slot = self.slots.entry(key).or_default();
        slot.pending = Some(value);
        slot.shown = Some(value);
        slot.held = true;
        slot.released_at = None;
    }

    /// The UI let go of `key` (the drag ended): its own value shows for [`ECHO_WINDOW`] more.
    pub fn release(&mut self, key: ControlKey, now: Instant) {
        if let Some(slot) = self.slots.get_mut(&key) {
            slot.held = false;
            slot.released_at = Some(now);
        }
    }

    /// What `key` shows instead of the model's value: its own while held and during the echo
    /// window after the release, `None` afterwards.
    pub fn shown(&self, key: ControlKey, now: Instant) -> Option<ControlValue> {
        let slot = self.slots.get(&key)?;
        let showing = slot.held || slot.released_at.is_some_and(|at| now < at + ECHO_WINDOW);
        showing.then_some(slot.shown).flatten()
    }

    /// The values to send now: of every key with a pending value and no request in flight (a
    /// seek at most every [`SEEK_INTERVAL`] while held). The caller records each request with
    /// [`Controls::sent`].
    pub fn due(&mut self, now: Instant) -> Vec<(ControlKey, ControlValue)> {
        let mut due = Vec::new();
        for (key, slot) in &mut self.slots {
            if slot.in_flight.is_some() {
                continue;
            }
            let throttled = matches!(key, ControlKey::Seek(_))
                && slot.held
                && slot.last_sent.is_some_and(|at| now < at + SEEK_INTERVAL);
            if throttled {
                continue;
            }
            if let Some(value) = slot.pending.take() {
                due.push((*key, value));
            }
        }
        due
    }

    /// `key`'s value went out as request `id` at `now`.
    pub fn sent(&mut self, key: ControlKey, id: ReqId, now: Instant) {
        if let Some(slot) = self.slots.get_mut(&key) {
            slot.in_flight = Some(id);
            slot.last_sent = Some(now);
        }
    }

    /// The reply to `key`'s request arrived (or it failed): the slot is free.
    pub fn replied(&mut self, key: ControlKey) {
        if let Some(slot) = self.slots.get_mut(&key) {
            slot.in_flight = None;
        }
    }

    /// The helper went away: nothing is in flight any more, and what is pending waits for the
    /// next helper.
    pub fn helper_gone(&mut self) {
        for slot in self.slots.values_mut() {
            slot.in_flight = None;
        }
    }

    /// Forgets the slots with nothing left to do: released, their echo window over, nothing
    /// pending or in flight. Returns the keys whose echo window ended (the UI shows the model's
    /// value again).
    pub fn settle(&mut self, now: Instant) -> Vec<ControlKey> {
        let mut ended = Vec::new();
        self.slots.retain(|key, slot| {
            let over = !slot.held && slot.released_at.is_some_and(|at| now >= at + ECHO_WINDOW);
            if over && slot.shown.take().is_some() {
                ended.push(*key);
            }
            !(over && slot.pending.is_none() && slot.in_flight.is_none())
        });
        ended
    }

    /// The next instant something of the controls is due: an echo window ending, a throttled
    /// seek.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.slots
            .iter()
            .filter_map(|(key, slot)| {
                let echo = (!slot.held && slot.shown.is_some())
                    .then_some(slot.released_at)
                    .flatten()
                    .map(|at| at + ECHO_WINDOW);
                let seek = (matches!(key, ControlKey::Seek(_)) && slot.pending.is_some() && slot.in_flight.is_none())
                    .then_some(slot.last_sent)
                    .flatten()
                    .map(|at| at + SEEK_INTERVAL);
                echo.into_iter().chain(seek).min()
            })
            .min()
    }

    /// Clears everything (the panel was switched off).
    pub fn clear(&mut self) {
        self.slots.clear();
    }
}

#[cfg(test)]
mod tests {
    use skarn_panel_proto::panel::Req;

    use super::*;

    #[test]
    fn ids_start_at_1_and_skip_the_pending_ones() {
        let now = Instant::now();
        let mut requests = Requests::default();
        let first = requests.insert(&Req::WeatherRefresh, ReplyTarget::None, now);
        assert_eq!(first, ReqId(1));
        requests.next = ReqId(u32::MAX);
        assert_eq!(
            requests.insert(&Req::WeatherRefresh, ReplyTarget::None, now),
            ReqId(u32::MAX)
        );
        // The id after u32::MAX is 1, which is pending: 2.
        assert_eq!(requests.insert(&Req::WeatherRefresh, ReplyTarget::None, now), ReqId(2));
        assert_eq!(requests.answer(ReqId(1)), Answered::Pending(ReplyTarget::None));
        assert_eq!(requests.answer(ReqId(1)), Answered::Unknown, "answered twice");
        assert_eq!(requests.answer(ReqId(77)), Answered::Unknown, "never sent");
    }

    #[test]
    fn deadlines_follow_the_table_and_late_replies_are_dropped() {
        let now = Instant::now();
        let mut requests = Requests::default();
        let calc = requests.insert(
            &Req::Calc {
                generation: 4,
                query: "1+1".into(),
            },
            ReplyTarget::Calc { generation: 4 },
            now,
        );
        let power = requests.insert(
            &Req::Power {
                action: skarn_panel_proto::panel::PowerAction::Suspend,
            },
            ReplyTarget::Power,
            now,
        );
        assert_eq!(requests.next_deadline(), Some(now + Duration::from_secs(3)));
        let (expired, hung) = requests.expire(now + Duration::from_millis(2999));
        assert!(expired.is_empty() && !hung);
        let (expired, hung) = requests.expire(now + Duration::from_secs(3));
        assert_eq!(expired, [ReplyTarget::Calc { generation: 4 }]);
        assert!(!hung);
        assert_eq!(requests.answer(calc), Answered::Late);
        assert_eq!(requests.next_deadline(), Some(now + Duration::from_secs(120)));
        assert_eq!(requests.take_all(), [ReplyTarget::Power]);
        assert_eq!(requests.answer(power), Answered::Unknown);
    }

    #[test]
    fn three_timeouts_in_a_row_mean_a_hang_unless_the_helper_spoke() {
        let now = Instant::now();
        let later = now + Duration::from_secs(6);
        let mut requests = Requests::default();
        for _ in 0..2 {
            requests.insert(&Req::WeatherRefresh, ReplyTarget::None, now);
        }
        assert!(!requests.expire(later).1);
        requests.helper_spoke();
        requests.insert(&Req::WeatherRefresh, ReplyTarget::None, now);
        assert!(!requests.expire(later).1, "the helper spoke after the first two");
        requests.insert(&Req::WeatherRefresh, ReplyTarget::None, now);
        requests.insert(&Req::WeatherRefresh, ReplyTarget::None, now);
        assert!(requests.expire(later).1);
    }

    #[test]
    fn a_control_sends_one_value_at_a_time_and_the_last_one_lands() {
        let now = Instant::now();
        let key = ControlKey::Volume(NodeId(3));
        let mut controls = Controls::default();
        let mut requests = Requests::default();
        let mut sent = Vec::new();
        for step in 0..1000u32 {
            controls.set(key, ControlValue::Volume(step as f32 / 1000.0));
            for (key, value) in controls.due(now) {
                let id = requests.insert(&Req::WeatherRefresh, ReplyTarget::Control(key), now);
                controls.sent(key, id, now);
                sent.push((id, value));
            }
            assert!(requests.len() <= 1, "one in flight");
            // The helper answers every 100th step.
            if step % 100 == 99 {
                let (id, _) = *sent.last().unwrap();
                assert_eq!(requests.answer(id), Answered::Pending(ReplyTarget::Control(key)));
                controls.replied(key);
            }
        }
        // The last reply came after the last value was set: it goes out now.
        assert_eq!(controls.due(now), [(key, ControlValue::Volume(0.999))]);
        assert_eq!(sent.len(), 10, "one request per round trip, not one per value");
    }

    #[test]
    fn a_held_control_shows_its_own_value_until_the_echo_window_ends() {
        let now = Instant::now();
        let key = ControlKey::Volume(NodeId(1));
        let mut controls = Controls::default();
        assert_eq!(controls.shown(key, now), None);
        controls.set(key, ControlValue::Volume(0.5));
        assert_eq!(
            controls.shown(key, now + Duration::from_secs(60)),
            Some(ControlValue::Volume(0.5))
        );
        controls.release(key, now);
        assert_eq!(controls.next_deadline(), Some(now + ECHO_WINDOW));
        assert_eq!(
            controls.shown(key, now + ECHO_WINDOW / 2),
            Some(ControlValue::Volume(0.5))
        );
        assert_eq!(controls.shown(key, now + ECHO_WINDOW), None);
        controls.due(now);
        assert_eq!(controls.settle(now + ECHO_WINDOW), [key]);
        assert_eq!(controls.next_deadline(), None);
    }

    #[test]
    fn seeks_are_throttled_while_dragging_but_the_release_value_goes_out() {
        let now = Instant::now();
        let key = ControlKey::Seek(PlayerId(9));
        let mut controls = Controls::default();
        controls.set(key, ControlValue::SeekUs(1));
        assert_eq!(controls.due(now), [(key, ControlValue::SeekUs(1))]);
        controls.sent(key, ReqId(1), now);
        controls.replied(key);
        controls.set(key, ControlValue::SeekUs(2));
        assert!(controls.due(now + Duration::from_millis(50)).is_empty());
        assert_eq!(controls.next_deadline(), Some(now + SEEK_INTERVAL));
        controls.release(key, now + Duration::from_millis(60));
        assert_eq!(
            controls.due(now + Duration::from_millis(60)),
            [(key, ControlValue::SeekUs(2))]
        );
    }
}
