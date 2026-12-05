//! The remote control dialog: an application asks, through the portal's RemoteDesktop, to type,
//! point and touch as the user does ([`crate::portal::remote`]), and the user allows it or does
//! not.
//!
//! The card names the application and lists what it asked for, one line for each kind of device.
//! Cancel has the focus when the dialog appears, and Allow answers nothing in its first moments
//! ([`GUARD`], as the picker's Share): a key or a click meant for the window the dialog came up
//! over must not hand the seat to an application. Esc cancels, as in every dialog.

use std::time::Duration;

use skarn_protocols::portal::v1::server::skarn_remote_desktop_manager_v1::Device;
use smithay::{
    reexports::wayland_server::backend::ObjectId,
    utils::{Logical, Size},
};
use tracing::debug;

use super::{
    kit::{
        inset, rect, row_end, widget_id,
        widgets::{button, card, label, separator, ButtonKind, Ctx, BUTTON_HEIGHT},
        Align, Column, Frame, TextStyle, Theme, WidgetId, WidgetState,
    },
    picker::{AppInfo, GUARD},
    strings, Activation, Dialog, Modal, ModalOwner, Outcome, Reaction,
};
use crate::{decor::buttons::Glyph, state::Skarn};

/// What the portal asked the dialog for (`skarn_remote_desktop_manager_v1.create_session`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConsentSpec {
    /// The application asking, as xdg-desktop-portal names it (`""` for one that is not
    /// sandboxed).
    pub app_id: String,
    /// Its name, when the portal knows it.
    pub app_name: String,
    /// The window it asks from, which only chooses the output the dialog goes on.
    pub parent_window: String,
    /// What it wants to control: never empty.
    pub devices: Device,
}

/// The dialog's answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConsentOutcome {
    /// The application may control the seat.
    Allow,
    /// It may not: the user refused, or the dialog could not be shown.
    Deny(super::Cancel),
}

const CANCEL: WidgetId = widget_id("button/cancel");
const ALLOW: WidgetId = widget_id("button/allow");
const HEADER_ICON_ID: WidgetId = widget_id("header/icon");
const RULE: WidgetId = widget_id("footer/rule");

/// The card's padding.
const PAD: i32 = 24;
/// Between the card's parts.
const GAP: i32 = 16;
/// The header: the icon beside two lines.
const HEADER: i32 = 48;
const HEADER_ICON: i32 = 40;
/// From the card to the output's edge, at least.
const SCREEN_MARGIN: i32 = 32;
const CARD: i32 = 480;
const NARROW_CARD: i32 = 320;
/// One line of what the application may do, with the tick before it.
const ROW: i32 = 28;
const TICK: i32 = 16;
const TICK_GAP: i32 = 10;
const BUTTON_WIDTH: i32 = 96;
const BUTTON_GAP: i32 = 8;

/// The remote control dialog.
#[derive(Debug)]
pub struct ConsentDialog {
    app: AppInfo,
    devices: Device,
    /// When it appeared.
    shown_at: Option<Duration>,
    /// [`GUARD`] has passed since, as the last tick saw it.
    armed: bool,
}

impl ConsentDialog {
    /// A dialog for `spec`, asked for by `app`.
    pub fn new(spec: &ConsentSpec, app: AppInfo) -> ConsentDialog {
        ConsentDialog {
            app,
            devices: spec.devices,
            shown_at: None,
            armed: false,
        }
    }

    /// What the application may do, a line for each device it asked for.
    fn rows(&self) -> Vec<&'static str> {
        [
            (Device::Keyboard, strings::CONSENT_KEYBOARD),
            (Device::Pointer, strings::CONSENT_POINTER),
            (Device::Touchscreen, strings::CONSENT_TOUCHSCREEN),
        ]
        .into_iter()
        .filter(|(device, _)| self.devices.contains(*device))
        .map(|(_, line)| line)
        .collect()
    }

    /// Whether Allow answers at `now`: not in the dialog's first moments.
    fn can_allow(&self, now: Duration) -> bool {
        self.shown_at.is_some_and(|shown| now >= shown + GUARD)
    }
}

impl Dialog for ConsentDialog {
    fn layout(&self, theme: &Theme, state: &WidgetState, host: Size<i32, Logical>) -> Frame {
        let ctx = Ctx { theme, state };
        let card_w = (host.w - 2 * SCREEN_MARGIN).clamp(NARROW_CARD, CARD).min(host.w);
        let content_w = card_w - 2 * PAD;
        let rows = self.rows();
        let note_line = theme.line(TextStyle::Caption);
        let note_h = note_line * strings::CONSENT_NOTE.len() as i32;
        let card_h = (PAD + HEADER + GAP + ROW * rows.len() as i32 + GAP + note_h + GAP + 1 + GAP + BUTTON_HEIGHT + PAD)
            .min(host.h);

        let mut frame = Frame::new((card_w, card_h).into());
        let bounds = frame.bounds();
        card(&mut frame, &ctx, bounds);

        // The header: the application's icon (a window without one), the question and who asks.
        let icon = rect(PAD, PAD + 4, HEADER_ICON, HEADER_ICON);
        let has_icon =
            self.app.icon.name.is_some() || !self.app.icon.buffers.is_empty() || !self.app.icon.app_id.is_empty();
        if has_icon {
            frame.icon((HEADER_ICON_ID, 0), icon, &self.app.icon);
        } else {
            frame.glyph((HEADER_ICON_ID, 1), inset(icon, 4), Glyph::Window, theme.text_dim);
        }
        let x = PAD + HEADER_ICON + GAP;
        let w = content_w - HEADER_ICON - GAP;
        let title_h = theme.line(TextStyle::Title);
        let dim = Some(theme.text_dim);
        let title = rect(x, PAD, w, title_h);
        label(&mut frame, &ctx, title, strings::CONSENT_HEADING, TextStyle::Title, None, Align::Start);
        let line = rect(x, PAD + title_h + 4, w, theme.line(TextStyle::Body));
        let body = strings::consent_body(self.app.name.as_deref());
        label(&mut frame, &ctx, line, &body, TextStyle::Body, dim, Align::Start);

        // What it may do.
        let mut column = Column::new(PAD, PAD + HEADER + GAP, content_w);
        for (index, text) in rows.iter().enumerate() {
            let r = column.take(ROW);
            let tick = rect(r.loc.x, r.loc.y + (ROW - TICK) / 2, TICK, TICK);
            frame.glyph((widget_id("row/tick"), index as u8), tick, Glyph::Check, theme.text);
            let text_r = rect(r.loc.x + TICK + TICK_GAP, r.loc.y, r.size.w - TICK - TICK_GAP, ROW);
            label(&mut frame, &ctx, text_r, text, TextStyle::Body, None, Align::Start);
        }
        column.skip(GAP);
        for line in strings::CONSENT_NOTE {
            let note = column.take(note_line);
            label(&mut frame, &ctx, note, line, TextStyle::Caption, dim, Align::Start);
        }
        column.skip(GAP);

        separator(&mut frame, &ctx, RULE, column.take(1));
        column.skip(GAP);
        let buttons = row_end(column.take(BUTTON_HEIGHT), &[BUTTON_WIDTH, BUTTON_WIDTH], BUTTON_GAP);
        button(&mut frame, &ctx, CANCEL, buttons[0], strings::CANCEL, ButtonKind::Secondary, true);
        button(&mut frame, &ctx, ALLOW, buttons[1], strings::CONSENT_ALLOW, ButtonKind::Primary, self.armed);
        frame
    }

    /// Starts the guard, and gives Cancel the focus.
    fn shown(&mut self, state: &mut WidgetState, now: Duration) {
        self.shown_at = Some(now);
        self.armed = false;
        state.focused = Some(CANCEL);
    }

    /// Starts the guard again: Allow waits as long as when the dialog appeared.
    fn reshown(&mut self, now: Duration) -> bool {
        self.shown_at = Some(now);
        std::mem::replace(&mut self.armed, false)
    }

    fn activate(&mut self, id: WidgetId, _how: Activation, now: Duration) -> Reaction {
        match id {
            CANCEL => Reaction::Answer(Outcome::Consent(ConsentOutcome::Deny(super::Cancel::Dismissed))),
            ALLOW if self.can_allow(now) => Reaction::Answer(Outcome::Consent(ConsentOutcome::Allow)),
            _ => Reaction::Ignored,
        }
    }

    /// Enables Allow once [`GUARD`] has passed.
    fn tick(&mut self, now: Duration) -> bool {
        let due = self.can_allow(now);
        let changed = due && !self.armed;
        self.armed |= due;
        if changed {
            debug!("the remote control dialog takes Allow from now on");
        }
        changed
    }
}

impl Skarn {
    /// Shows the remote control dialog for the session `session`, which
    /// [`Skarn::remote_consent_answered`] hears the answer of.
    pub fn show_consent_dialog(&mut self, session: ObjectId, spec: &ConsentSpec) {
        let parent = self.resolve_parent_window(&spec.parent_window);
        let app = self.dialog_app(&spec.app_id, &spec.app_name, parent.as_ref());
        debug!(
            ?session,
            app_id = spec.app_id,
            app = app.name,
            devices = ?spec.devices,
            parent = parent.is_some(),
            "remote control asked for"
        );
        let modal = ConsentDialog::new(spec, app);
        self.ui_open(Modal::new(modal), ModalOwner::Remote(session), parent);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dialog(devices: Device) -> ConsentDialog {
        let spec = ConsentSpec {
            app_id: "org.example.Remote".into(),
            app_name: String::new(),
            parent_window: String::new(),
            devices,
        };
        ConsentDialog::new(&spec, AppInfo::default())
    }

    #[test]
    fn allow_answers_only_after_the_guard_and_cancel_at_once() {
        let mut dialog = dialog(Device::Keyboard | Device::Pointer);
        let mut state = WidgetState::default();
        let shown = Duration::from_secs(10);
        dialog.shown(&mut state, shown);
        assert_eq!(state.focused, Some(CANCEL), "Enter cancels a dialog that just appeared");
        let click = Activation::Click { double: false };
        assert!(matches!(dialog.activate(ALLOW, click, shown), Reaction::Ignored));
        assert!(matches!(
            dialog.activate(ALLOW, Activation::Enter, shown + GUARD - Duration::from_millis(1)),
            Reaction::Ignored
        ));
        assert!(!dialog.tick(shown + GUARD - Duration::from_millis(1)));
        assert!(dialog.tick(shown + GUARD), "Allow is drawn enabled from now");
        assert!(!dialog.tick(shown + GUARD * 2));
        assert!(matches!(
            dialog.activate(ALLOW, click, shown + GUARD),
            Reaction::Answer(Outcome::Consent(ConsentOutcome::Allow))
        ));
        assert!(matches!(
            dialog.activate(CANCEL, click, shown),
            Reaction::Answer(Outcome::Consent(ConsentOutcome::Deny(super::super::Cancel::Dismissed)))
        ));

        // Seen again (another output, back from another terminal): the guard starts over.
        assert!(dialog.reshown(shown + GUARD * 3));
        assert!(matches!(dialog.activate(ALLOW, click, shown + GUARD * 3), Reaction::Ignored));
    }

    #[test]
    fn the_card_lists_what_was_asked_for() {
        assert_eq!(dialog(Device::Keyboard).rows(), [strings::CONSENT_KEYBOARD]);
        assert_eq!(
            dialog(Device::all()).rows(),
            [strings::CONSENT_KEYBOARD, strings::CONSENT_POINTER, strings::CONSENT_TOUCHSCREEN]
        );
        assert_eq!(
            dialog(Device::Pointer | Device::Touchscreen).rows(),
            [strings::CONSENT_POINTER, strings::CONSENT_TOUCHSCREEN]
        );
    }
}
