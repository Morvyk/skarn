//! The notifications' rules as pure functions (03 §6.6, contract A15, A18): the age labels and
//! the instant each next changes, the reading time a toast is shown for, which notifications
//! toast, and what a click on a card does. Nothing here reads a clock: every instant is an
//! argument, so each rule is tested at its boundaries.

use std::time::Duration;

use skarn_panel_proto::panel::{Notification, Urgency};

use crate::panel::config::NotificationsConfig;

/// A minute, an hour and a day, in seconds: the units of the age labels.
const MINUTE: i64 = 60;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;

/// Whole seconds from `received_unix_ms` to `now_unix_ms`, never negative (a sender's clock, or
/// the wall clock set back, may put it in the future).
pub fn age_seconds(now_unix_ms: i64, received_unix_ms: i64) -> i64 {
    now_unix_ms.saturating_sub(received_unix_ms).max(0) / 1000
}

/// The unit an age of `seconds` is shown in: seconds under a minute, then minutes, hours, days.
fn unit(seconds: i64) -> (i64, &'static str) {
    if seconds < MINUTE {
        (1, "s")
    } else if seconds < HOUR {
        (MINUTE, "m")
    } else if seconds < DAY {
        (HOUR, "h")
    } else {
        (DAY, "d")
    }
}

/// The age label of a notification received at `received_unix_ms`, at `now_unix_ms`: `12s`,
/// `3m`, `5h`, `2d` (the port's `Utils.qml` rule, 03 §6.6.3).
pub fn age_label(now_unix_ms: i64, received_unix_ms: i64) -> String {
    let seconds = age_seconds(now_unix_ms, received_unix_ms);
    let (unit, suffix) = unit(seconds);
    format!("{}{suffix}", seconds / unit)
}

/// The wall instant (Unix ms) the age label of a notification received at `received_unix_ms`
/// next reads something else: `received + (⌊age / unit⌋ + 1) · unit` (A15), so a label turns
/// from `1m` to `2m` at an age of exactly 120 s, not at the minute boundary after it.
pub fn next_label_change(now_unix_ms: i64, received_unix_ms: i64) -> i64 {
    let seconds = age_seconds(now_unix_ms, received_unix_ms);
    let (unit, _) = unit(seconds);
    let next = (seconds / unit + 1).saturating_mul(unit);
    received_unix_ms.saturating_add(next.saturating_mul(1000))
}

/// Whether the age label shows seconds at `now_unix_ms` (the clock then ticks every second
/// while it is visible, A15).
pub fn shows_seconds(now_unix_ms: i64, received_unix_ms: i64) -> bool {
    age_seconds(now_unix_ms, received_unix_ms) < MINUTE
}

/// The notification's text as the reading time counts it: the summary, a space, the body's
/// spans without their styles.
pub fn reading_text(notification: &Notification) -> String {
    let mut text = notification.summary.clone();
    text.push(' ');
    for span in &notification.body.spans {
        text.push_str(&span.text);
    }
    text
}

/// How many words `text` is worth to a reader (HS §3): its words, or its characters that are not
/// white space in fives when that is more (a long URL, a line of CJK without spaces).
pub fn reading_units(text: &str) -> f64 {
    let words = text.split_whitespace().count() as f64;
    let characters = text.chars().filter(|c| !c.is_whitespace()).count() as f64;
    words.max(characters / 5.0)
}

/// How long `notification` toasts (03 §6.6.4 with A18): 2 s, plus 230 words a minute of its text,
/// plus 1 s for an image and 1.5 s for action buttons, clamped to `toast_min_seconds`…
/// `toast_max_seconds`; the sender's `expire_timeout` can only lengthen it, and only with
/// `honour_app_timeout`. A critical notification never times out (`None`).
pub fn toast_duration(notification: &Notification, config: &NotificationsConfig) -> Option<Duration> {
    if notification.urgency == Urgency::Critical {
        return None;
    }
    let units = reading_units(&reading_text(notification));
    let mut ms = 2000.0 + units * 60_000.0 / 230.0;
    if notification.image.is_some() {
        ms += 1000.0;
    }
    if !notification.actions.is_empty() {
        ms += 1500.0;
    }
    let min = f64::from(config.toast_min_seconds.max(0.0)) * 1000.0;
    let max = (f64::from(config.toast_max_seconds) * 1000.0).max(min);
    let mut ms = ms.clamp(min, max).floor() as u64;
    if config.honour_app_timeout && notification.expire_timeout_ms > 0 {
        ms = ms.max(notification.expire_timeout_ms as u64);
    }
    Some(Duration::from_millis(ms))
}

/// What stands in the way of a new toast (03 §6.6.4, C16, A18).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ToastGate {
    /// Do Not Disturb is on (`Prefs.dnd`).
    pub dnd: bool,
    /// `[panel.notifications] critical_in_dnd`.
    pub critical_in_dnd: bool,
    /// The session is locked.
    pub locked: bool,
    /// The history popup is open: what arrives shows there.
    pub history_open: bool,
    /// The focused output shows a fullscreen window.
    pub fullscreen: bool,
}

impl ToastGate {
    /// Whether toasts that show must hide now (they stay in the history): locked, the history
    /// open, or fullscreen on the focused output. Critical ones too (C16, P "never").
    pub fn suppressed(&self) -> bool {
        self.locked || self.history_open || self.fullscreen
    }

    /// Whether a notification that arrived toasts: not while suppressed, and not in Do Not
    /// Disturb unless it is critical and `critical_in_dnd` lets it through.
    pub fn lets_through(&self, critical: bool) -> bool {
        !self.suppressed() && (!self.dnd || (critical && self.critical_in_dnd))
    }
}

/// Whether a click anywhere on the card invokes the notification (C17): it has a default action
/// (the helper folds a `default` key and a single unlabelled action into `default_action`) and
/// its sender is still there to hear it.
pub fn card_clickable(notification: &Notification) -> bool {
    notification.default_action && notification.alive
}

/// Whether the notification is in the history and the bell's count: every one but the
/// transient ones, which only toast (A18).
pub fn in_history(notification: &Notification) -> bool {
    !notification.transient
}

#[cfg(test)]
mod tests {
    use skarn_panel_proto::panel::{IconRef, NotifAction, NotifId, RichText, Span};

    use super::*;

    fn notification(summary: &str, body: &str) -> Notification {
        Notification {
            id: NotifId(1),
            app_name: "app".into(),
            app_icon: IconRef::None,
            desktop_entry: None,
            sender_pids: Vec::new(),
            summary: summary.into(),
            body: RichText {
                spans: vec![Span {
                    text: body.into(),
                    ..Span::default()
                }],
                links: Vec::new(),
            },
            actions: Vec::new(),
            default_action: false,
            action_icons: false,
            image: None,
            urgency: Urgency::Normal,
            category: None,
            resident: false,
            transient: false,
            expire_timeout_ms: -1,
            received_unix_ms: 0,
            alive: true,
        }
    }

    fn ms(notification: &Notification, config: &NotificationsConfig) -> Option<u128> {
        toast_duration(notification, config).map(|d| d.as_millis())
    }

    #[test]
    fn age_labels_boundaries() {
        let at = |seconds: i64| age_label(1_000_000 + seconds * 1000, 1_000_000);
        assert_eq!(at(0), "0s");
        assert_eq!(at(59), "59s");
        assert_eq!(at(60), "1m");
        assert_eq!(at(3599), "59m");
        assert_eq!(at(3600), "1h");
        assert_eq!(at(86_399), "23h");
        assert_eq!(at(86_400), "1d");
        assert_eq!(at(3 * 86_400 + 5), "3d");
        // Received in the future (a clock set back): no negative age.
        assert_eq!(at(-30), "0s");
        // Part of a second does not count.
        assert_eq!(age_label(1_000_999, 1_000_000), "0s");
    }

    #[test]
    fn a_notification_received_at_half_past_reads_2m_at_120_s() {
        // Received at 14:05:30; the minute ticks come at :06:00 and :07:00, but the label moves
        // at the age it names (A15).
        let received = 1_790_517_930_000;
        let at = |seconds: i64| received + seconds * 1000;
        assert_eq!(age_label(at(90), received), "1m", "the tick at 14:07:00");
        assert_eq!(next_label_change(at(90), received), at(120));
        assert_eq!(age_label(at(119), received), "1m");
        assert_eq!(age_label(at(120), received), "2m");
        assert_eq!(next_label_change(at(120), received), at(180));
        // Seconds change every second, until the minute.
        assert!(shows_seconds(at(59), received) && !shows_seconds(at(60), received));
        assert_eq!(next_label_change(at(12), received), at(13));
        assert_eq!(next_label_change(at(59), received), at(60));
        // Hours and days.
        assert_eq!(next_label_change(at(3599), received), at(3600));
        assert_eq!(next_label_change(at(3600), received), at(7200));
        assert_eq!(next_label_change(at(86_399), received), at(86_400));
        assert_eq!(next_label_change(at(86_400), received), at(2 * 86_400));
        // In the future: it reads 0s until it is a second old.
        assert_eq!(next_label_change(received - 5000, received), received + 1000);
    }

    #[test]
    fn reading_time_examples() {
        let config = NotificationsConfig::default();
        // Nothing to read: the minimum.
        assert_eq!(ms(&notification("", ""), &config), Some(4000));
        // Ten words: 2000 + 10 · 60000 / 230.
        let ten = notification("one two three four five", "six seven eight nine ten");
        assert_eq!(reading_units(&reading_text(&ten)), 10.0);
        assert_eq!(ms(&ten, &config), Some(4608));
        // A 300-character URL is 60 units, a line of 50 CJK characters 10.
        let url = format!("https://example.org/{}", "a".repeat(280));
        assert_eq!(reading_units(&url), 60.0);
        let cjk = "字".repeat(50);
        assert_eq!(reading_units(&cjk), 10.0);
        // An image and buttons add 2.5 s.
        let mut rich = ten.clone();
        rich.image = Some(skarn_panel_proto::panel::ImageId([7; 16]));
        rich.actions = vec![NotifAction {
            key: "reply".into(),
            label: "Reply".into(),
        }];
        assert_eq!(ms(&rich, &config), Some(4608 + 2500));
        // Critical: no timeout at all.
        let mut critical = ten.clone();
        critical.urgency = Urgency::Critical;
        assert_eq!(ms(&critical, &config), None);
        // A long text is clamped to the maximum.
        let long = notification("x", &"word ".repeat(500));
        assert_eq!(ms(&long, &config), Some(20_000));

        // expire_timeout is ignored by default (A18) …
        let mut timed = ten.clone();
        timed.expire_timeout_ms = 30_000;
        assert_eq!(ms(&timed, &config), Some(4608));
        // … and with honour_app_timeout it lengthens, never shortens.
        let honour = NotificationsConfig {
            honour_app_timeout: true,
            ..NotificationsConfig::default()
        };
        assert_eq!(ms(&timed, &honour), Some(30_000));
        timed.expire_timeout_ms = 1000;
        assert_eq!(ms(&timed, &honour), Some(4608));
        // The clamp follows the config.
        let short = NotificationsConfig {
            toast_min_seconds: 1.0,
            toast_max_seconds: 3.0,
            ..NotificationsConfig::default()
        };
        assert_eq!(ms(&notification("", ""), &short), Some(2000));
        assert_eq!(ms(&ten, &short), Some(3000));
    }

    #[test]
    fn click_rule() {
        // The helper folds a single unlabelled action into the default (C17).
        let mut single = notification("Mail", "");
        single.default_action = true;
        assert!(card_clickable(&single));
        assert!(single.actions.is_empty(), "no button");
        // `default` and others: the card clicks, the others are buttons.
        let mut both = single.clone();
        both.actions = vec![NotifAction {
            key: "reply".into(),
            label: "Reply".into(),
        }];
        assert!(card_clickable(&both));
        // Two labelled actions: two buttons, the card itself does nothing.
        let mut two = notification("Call", "");
        two.actions = vec![
            NotifAction {
                key: "accept".into(),
                label: "Accept".into(),
            },
            NotifAction {
                key: "decline".into(),
                label: "Decline".into(),
            },
        ];
        assert!(!card_clickable(&two));
        // A sender that left can no longer be invoked.
        single.alive = false;
        assert!(!card_clickable(&single));
    }

    #[test]
    fn dnd_lets_critical_through() {
        let dnd = ToastGate {
            dnd: true,
            critical_in_dnd: true,
            ..ToastGate::default()
        };
        assert!(!dnd.lets_through(false));
        assert!(dnd.lets_through(true));
        let strict = ToastGate {
            critical_in_dnd: false,
            ..dnd
        };
        assert!(!strict.lets_through(true));
        assert!(ToastGate::default().lets_through(false));
        // Suppression wins over everything, criticals included (C16).
        for gate in [
            ToastGate {
                fullscreen: true,
                ..dnd
            },
            ToastGate { locked: true, ..dnd },
            ToastGate {
                history_open: true,
                ..dnd
            },
        ] {
            assert!(gate.suppressed());
            assert!(!gate.lets_through(true) && !gate.lets_through(false));
        }
    }

    #[test]
    fn transients_stay_out_of_the_history() {
        let mut n = notification("x", "");
        assert!(in_history(&n));
        n.transient = true;
        assert!(!in_history(&n));
    }
}
