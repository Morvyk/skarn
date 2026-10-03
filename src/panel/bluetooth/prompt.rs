//! The pairing card (05 §2.5, §2.8.3): what the popup shows in place of its lists while bluetoothd
//! waits for the user, and the remote-initiated prompt that opens the popup by itself.
//!
//! * **Six kinds** ([`BtPromptKind`]): *Confirm* shows the six digits and asks whether the other
//!   device shows them too; *EnterPasskey* and *EnterPin* have a masked field; *DisplayPasskey* and
//!   *DisplayPin* show what the user must type on the device (the passkey with dots for the digits
//!   typed so far); *Authorize* and *AuthorizeService* ask a plain question with Reject, Accept and
//!   Accept and trust.
//! * **Typed PINs and passkeys are secrets (05 §4.2).** The field is the kit's [`SecretEdit`]: a dot
//!   per character, never the text; paste is allowed; Return or the button moves the page into a
//!   [`skarn_panel_proto::panel::Secret`] and `cx.world.secrets.answer` hands it to the helper at
//!   the end of the input event, never as an [`Intent`] (which is cloned and recorded). The field
//!   is zeroed on submit, on cancel, when the popup closes (its page is dropped) and after
//!   [`IDLE_CLEAR`] without a key.
//! * **A remote-initiated prompt opens the popup without taking the keyboard** (05 §2.8.3): Skarn
//!   opens it by itself with `KeyboardMode::OnClick`, so a nearby device cannot make a key the user
//!   types into another window land here; no modal, no grab. While another popup is open it does
//!   not open: the button's dot lights and the prompt waits for the click. Closing the popup
//!   leaves the prompt with the helper, which rejects it after 55 s.

use std::{sync::Arc, time::Duration};

use super::{strings, BluetoothPopup, Part};
use crate::{
    panel::{
        component::{Cx, Intent, PopupId},
        core::ReplyTarget,
        host::{AnchorSpec, AnchorState},
        theme::PanelText,
    },
    state::Skarn,
    ui::{
        kit::{
            layout::LayoutCx,
            rect, widget_id,
            widgets::{
                button,
                entry::{secret_entry, SecretKey},
                ButtonKind, Ctx,
            },
            Align, Frame, RichText, WidgetId,
        },
        UiKey,
    },
};
use skarn_panel_proto::panel::{BtPrompt, BtPromptKind, PromptId, PromptRef, Req};

/// A field left alone is zeroed after this long (the polkit dialog's rule).
pub const IDLE_CLEAR: Duration = Duration::from_secs(30);

const CARD_PAD: i32 = 24;
const BUTTON_H: i32 = 36;
const GAP: i32 = 12;
const FIELD_H: i32 = 36;

const TITLE: WidgetId = widget_id("bluetooth/prompt/title");
const CODE: WidgetId = widget_id("bluetooth/prompt/code");
const HINT: WidgetId = widget_id("bluetooth/prompt/hint");
const FIELD: WidgetId = widget_id("bluetooth/prompt/field");
const ACCEPT: WidgetId = widget_id("bluetooth/prompt/accept");
const TRUST: WidgetId = widget_id("bluetooth/prompt/trust");
const REJECT: WidgetId = widget_id("bluetooth/prompt/reject");

/// The words of a prompt, as the card shows them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Words {
    pub title: String,
    /// The big line: the six digits (grouped), the PIN, or nothing.
    pub code: Option<String>,
    pub hint: String,
    /// The button that says no, and the one that says yes; Accept and trust (Authorize kinds).
    pub reject: &'static str,
    pub accept: Option<&'static str>,
    pub trust: Option<&'static str>,
}

/// What `prompt` says.
pub fn words(prompt: &BtPrompt) -> Words {
    let name = prompt.name.as_str();
    let (title, code, hint, reject, accept, trust) = match &prompt.kind {
        BtPromptKind::Confirm { passkey } => (
            title_of(prompt),
            Some(group(passkey)),
            strings::confirm_hint(name),
            if prompt.local { strings::CANCEL } else { strings::REJECT },
            Some(if prompt.local { strings::PAIR } else { strings::ACCEPT }),
            None,
        ),
        BtPromptKind::EnterPasskey => (
            title_of(prompt),
            None,
            format!("{} {}", strings::type_passkey_hint(name), strings::ENTER_HINT),
            strings::CANCEL,
            Some(strings::PAIR),
            None,
        ),
        BtPromptKind::EnterPin => (
            title_of(prompt),
            None,
            format!("{} {}", strings::type_pin_hint(name), strings::ENTER_HINT),
            strings::CANCEL,
            Some(strings::PAIR),
            None,
        ),
        BtPromptKind::DisplayPasskey { passkey, .. } => (
            title_of(prompt),
            Some(group(passkey)),
            strings::display_hint(name),
            strings::CANCEL,
            None,
            None,
        ),
        BtPromptKind::DisplayPin { pin } => (
            title_of(prompt),
            Some(pin.clone()),
            strings::display_hint(name),
            strings::CANCEL,
            None,
            None,
        ),
        BtPromptKind::Authorize => (
            strings::connect_title(name),
            None,
            strings::authorize_hint(name),
            strings::REJECT,
            Some(strings::ACCEPT),
            Some(strings::ACCEPT_TRUST),
        ),
        BtPromptKind::AuthorizeService { service } => (
            strings::connect_title(name),
            None,
            strings::service_hint(name, service),
            strings::REJECT,
            Some(strings::ACCEPT),
            Some(strings::ACCEPT_TRUST),
        ),
    };
    Words {
        title,
        code,
        hint,
        reject,
        accept,
        trust,
    }
}

fn title_of(prompt: &BtPrompt) -> String {
    if prompt.local {
        strings::pair_title(&prompt.name)
    } else {
        strings::remote_title(&prompt.name)
    }
}

/// Six digits as two groups of three ("123 456"); anything else as it is.
pub fn group(passkey: &str) -> String {
    if passkey.len() == 6 && passkey.bytes().all(|byte| byte.is_ascii_digit()) {
        format!("{} {}", &passkey[..3], &passkey[3..])
    } else {
        passkey.to_owned()
    }
}

/// "Typed so far" as dots for a passkey of six digits: filled for the digits typed.
pub fn progress(entered: u16) -> String {
    (0..6u16)
        .map(|index| if index < entered { "\u{25cf}" } else { "\u{25cb}" })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether `c` may be typed into the field of `kind`, and how many characters it takes.
pub fn accepts(kind: &BtPromptKind, c: char, len: usize) -> bool {
    match kind {
        BtPromptKind::EnterPasskey => c.is_ascii_digit() && len < 6,
        BtPromptKind::EnterPin => c.is_ascii_alphanumeric() && len < 16,
        _ => false,
    }
}

/// The state of the card inside the popup: the field's content and when it was last touched.
#[derive(Default)]
pub struct Card {
    pub secret: std::cell::RefCell<crate::ui::kit::widgets::entry::SecretEdit>,
    /// The monotonic time of the last key, for [`IDLE_CLEAR`].
    pub last_key: std::cell::Cell<Option<Duration>>,
}

impl Card {
    /// Zeroes the field when it has been left alone too long, as of `now`.
    pub fn idle_clear(&self, now: Duration) {
        if let Some(at) = self.last_key.get() {
            if now >= at + IDLE_CLEAR {
                self.secret.borrow_mut().clear();
                self.last_key.set(None);
            }
        }
    }

    /// When the idle clear is due, if the field holds something.
    pub fn next_change(&self) -> Option<Duration> {
        let at = self.last_key.get()?;
        (!self.secret.borrow().is_empty()).then_some(at + IDLE_CLEAR)
    }

    pub fn clear(&self) {
        self.secret.borrow_mut().clear();
        self.last_key.set(None);
    }
}

impl BluetoothPopup {
    /// The prompt that shows, if bluetoothd is waiting for the user.
    pub(super) fn prompt(&self) -> Option<&BtPrompt> {
        self.view.prompts.first()
    }

    /// The card's height at `width`.
    pub(super) fn prompt_height(&self, prompt: &BtPrompt, cx: &Cx<'_>, lcx: &mut LayoutCx<'_, '_>, width: i32) -> i32 {
        let words = words(prompt);
        let theme = cx.theme;
        let mut height = CARD_PAD + theme.line(PanelText::Title);
        if words.code.is_some() {
            height += GAP + theme.line(PanelText::Display(30));
            if matches!(prompt.kind, BtPromptKind::DisplayPasskey { .. }) {
                height += theme.line(PanelText::Body);
            }
        }
        if matches!(prompt.kind, BtPromptKind::EnterPasskey | BtPromptKind::EnterPin) {
            height += GAP + FIELD_H;
        }
        let hint = Arc::new(RichText::plain(&words.hint));
        let paragraph = lcx
            .measure
            .paragraph(&hint, theme.font(PanelText::Body), (width - 2 * CARD_PAD).max(1), 3);
        height += GAP + paragraph.height + GAP + BUTTON_H + CARD_PAD;
        height
    }

    /// Draws the card in a frame `width` wide.
    pub(super) fn draw_prompt(
        &self,
        frame: &mut Frame,
        ctx: &Ctx<'_>,
        cx: &Cx<'_>,
        lcx: &mut LayoutCx<'_, '_>,
        prompt: &BtPrompt,
        width: i32,
    ) {
        let theme = cx.theme;
        let words = words(prompt);
        let usable = !self.view.stale;
        self.card.idle_clear(cx.now.mono);
        let inner = width - 2 * CARD_PAD;
        let mut y = CARD_PAD;
        let title_font = theme.font(PanelText::Title);
        let title_line = theme.line(PanelText::Title);
        frame.text(
            (TITLE, 0),
            rect(CARD_PAD, y, inner, title_line),
            &words.title,
            title_font,
            theme.text,
            Align::Centre,
        );
        y += title_line;
        if let Some(code) = &words.code {
            y += GAP;
            let font = theme.font(PanelText::Display(30));
            let line = theme.line(PanelText::Display(30));
            frame.text(
                (CODE, 0),
                rect(CARD_PAD, y, inner, line),
                code,
                font,
                theme.text,
                Align::Centre,
            );
            y += line;
            if let BtPromptKind::DisplayPasskey { entered, .. } = &prompt.kind {
                let body = theme.line(PanelText::Body);
                frame.text(
                    (CODE, 1),
                    rect(CARD_PAD, y, inner, body),
                    &progress(*entered),
                    theme.font(PanelText::Body),
                    theme.accent,
                    Align::Centre,
                );
                y += body;
            }
        }
        if matches!(prompt.kind, BtPromptKind::EnterPasskey | BtPromptKind::EnterPin) {
            y += GAP;
            let r = rect(CARD_PAD, y, inner, FIELD_H);
            let focused = ctx.state.focused == Some(FIELD);
            let placeholder = match prompt.kind {
                BtPromptKind::EnterPasskey => strings::PASSKEY_PLACEHOLDER,
                _ => strings::PIN_PLACEHOLDER,
            };
            secret_entry(
                frame,
                ctx,
                lcx.measure,
                FIELD,
                r,
                &self.card.secret.borrow(),
                placeholder,
                focused,
            );
            self.note(FIELD, Part::PromptField);
            y += FIELD_H;
        }
        y += GAP;
        let hint = Arc::new(RichText::plain(&words.hint));
        let paragraph = lcx
            .measure
            .paragraph(&hint, theme.font(PanelText::Body), inner.max(1), 3);
        frame.paragraph(
            (HINT, 0),
            rect(CARD_PAD, y, inner, paragraph.height),
            &hint,
            theme.font(PanelText::Body),
            theme.subtext,
            theme.accent,
            3,
            Align::Centre,
        );
        y += paragraph.height + GAP;

        // The buttons, from the right: the yes (the primary), Accept and trust, and the no.
        let mut right = width - CARD_PAD;
        let place = |label: &str, measure: &mut crate::ui::kit::measure::TextMeasure<'_>, right: &mut i32| {
            let w = measure.width(label, theme.font(PanelText::Strong)) + 32;
            *right -= w;
            let r = rect(*right, y, w, BUTTON_H);
            *right -= 8;
            r
        };
        let id = prompt.id;
        if let Some(label) = words.accept {
            let r = place(label, lcx.measure, &mut right);
            button(frame, ctx, ACCEPT, r, label, ButtonKind::Primary, usable);
            self.note(ACCEPT, Part::PromptAccept(id));
        }
        if let Some(label) = words.trust {
            let r = place(label, lcx.measure, &mut right);
            button(frame, ctx, TRUST, r, label, ButtonKind::Secondary, usable);
            self.note(TRUST, Part::PromptTrust(id));
        }
        let r = place(words.reject, lcx.measure, &mut right);
        button(frame, ctx, REJECT, r, words.reject, ButtonKind::Secondary, true);
        self.note(REJECT, Part::PromptReject(id));
    }

    /// A click or Enter on a widget of the card.
    pub(super) fn prompt_activate(&mut self, cx: &Cx<'_>, part: Part, pressed: bool, by_key: bool) -> Vec<Intent> {
        let Some(prompt) = self.prompt().cloned() else {
            return Vec::new();
        };
        let helper = |accept: bool, trust: bool| Intent::Helper {
            body: Req::PromptDecision {
                prompt: PromptRef::Bt(prompt.id),
                accept,
                trust,
            },
            target: ReplyTarget::Bluetooth,
        };
        if !pressed {
            return Vec::new();
        }
        match part {
            // Enter in the field sends it; a click only focuses it.
            Part::PromptField if by_key => {
                self.submit(cx, &prompt);
                Vec::new()
            }
            Part::PromptReject(_) => {
                self.card.clear();
                vec![helper(false, false)]
            }
            Part::PromptTrust(_) if !self.view.stale => vec![helper(true, true)],
            Part::PromptAccept(_) if !self.view.stale => match prompt.kind {
                BtPromptKind::EnterPasskey | BtPromptKind::EnterPin => {
                    self.submit(cx, &prompt);
                    Vec::new()
                }
                _ => vec![helper(true, false)],
            },
            _ => Vec::new(),
        }
    }

    /// Moves the typed PIN or passkey to the helper, through the outbox.
    fn submit(&mut self, cx: &Cx<'_>, prompt: &BtPrompt) {
        if self.view.stale || self.card.secret.borrow().is_empty() {
            return;
        }
        let taken = self.card.secret.borrow_mut().take();
        self.card.last_key.set(None);
        if let Ok(secret) = taken {
            cx.world.secrets.answer(PromptRef::Bt(prompt.id), secret);
        }
    }

    /// A key for the card's field; `Some` when it was the field's.
    pub(super) fn prompt_key(&mut self, cx: &Cx<'_>, key: &UiKey) -> Option<Vec<Intent>> {
        let prompt = self.prompt().cloned()?;
        if !matches!(prompt.kind, BtPromptKind::EnterPasskey | BtPromptKind::EnterPin) {
            return None;
        }
        let typed = crate::ui::kit::widgets::entry::SecretEdit::key(key)?;
        self.card.last_key.set(Some(cx.now.mono));
        match typed {
            SecretKey::Insert(c) => {
                let len = self.card.secret.borrow().chars();
                if accepts(&prompt.kind, c, len) {
                    self.card.secret.borrow_mut().apply(SecretKey::Insert(c));
                }
            }
            SecretKey::Submit => self.submit(cx, &prompt),
            other => {
                self.card.secret.borrow_mut().apply(other);
            }
        }
        Some(Vec::new())
    }

    /// Text pasted into the field (a password manager's): only what the field takes.
    pub(super) fn prompt_paste(&mut self, cx: &Cx<'_>, text: &str) -> bool {
        let Some(prompt) = self.prompt().cloned() else {
            return false;
        };
        if !matches!(prompt.kind, BtPromptKind::EnterPasskey | BtPromptKind::EnterPin) {
            return false;
        }
        self.card.last_key.set(Some(cx.now.mono));
        for c in text.chars() {
            let len = self.card.secret.borrow().chars();
            if accepts(&prompt.kind, c, len) {
                self.card.secret.borrow_mut().apply(SecretKey::Insert(c));
            }
        }
        true
    }

    pub(super) fn prompt_anchors(&self, cx: &Cx<'_>, prompt: &BtPrompt) -> Vec<AnchorSpec> {
        self.card.idle_clear(cx.now.mono);
        let words = words(prompt);
        let stale = self.view.stale;
        let mut anchors = vec![AnchorSpec::widget("bluetooth:prompt", TITLE).label(words.title.clone())];
        if let Some(code) = &words.code {
            anchors.push(AnchorSpec::widget("bluetooth:prompt:code", CODE).label(code.clone()));
        }
        if matches!(prompt.kind, BtPromptKind::EnterPasskey | BtPromptKind::EnterPin) {
            // A password field's label is its dot count, never the text (04 §2.2).
            anchors.push(
                AnchorSpec::widget("bluetooth:prompt:field", FIELD)
                    .label(crate::ui::kit::text::DOT.repeat(self.card.secret.borrow().chars())),
            );
        }
        let state = AnchorState {
            stale,
            ..AnchorState::default()
        };
        if let Some(label) = words.accept {
            anchors.push(
                AnchorSpec::widget("bluetooth:prompt:accept", ACCEPT)
                    .label(label)
                    .state(state),
            );
        }
        if let Some(label) = words.trust {
            anchors.push(
                AnchorSpec::widget("bluetooth:prompt:trust", TRUST)
                    .label(label)
                    .state(state),
            );
        }
        anchors.push(AnchorSpec::widget("bluetooth:prompt:reject", REJECT).label(words.reject));
        anchors
    }
}

impl Skarn {
    /// A prompt a nearby device caused opens the popup, once, without the keyboard (05 §2.8.3).
    /// Nothing happens while another popup is open (the button's dot says a prompt waits), while
    /// the session is locked, or for a prompt this has opened for already.
    pub(crate) fn panel_bt_prompt_open(&mut self) {
        let prompts: Vec<(PromptId, bool)> = self
            .panel
            .core
            .model
            .bt_prompts()
            .map(|prompt| (prompt.id, prompt.local))
            .collect();
        let Some((id, local)) = prompts.first().copied() else {
            self.panel.ui.bt_prompt_seen = 0;
            return;
        };
        if local || id.0 <= self.panel.ui.bt_prompt_seen || self.panel.ui.popup.is_some() || self.is_locked() {
            return;
        }
        let output = self
            .space
            .outputs()
            .map(|output| output.name())
            .find(|name| self.panel.ui.bar_of(name).is_some());
        let Some(output) = output else { return };
        if self.panel_toggle_popup(&PopupId::Bluetooth, &output, None) {
            self.panel.ui.bt_prompt_seen = id.0;
        }
    }
}

#[cfg(test)]
mod tests {
    use skarn_panel_proto::panel::PromptId;

    use super::*;

    fn prompt(kind: BtPromptKind, local: bool) -> BtPrompt {
        crate::panel::fixtures_bt::prompt(kind, local)
    }

    #[test]
    fn a_field_left_alone_is_zeroed_after_thirty_seconds() {
        let card = Card::default();
        let t0 = Duration::from_secs(100);
        card.secret.borrow_mut().apply(SecretKey::Insert('a'));
        card.last_key.set(Some(t0));
        assert_eq!(card.next_change(), Some(t0 + IDLE_CLEAR));
        card.idle_clear(t0 + Duration::from_secs(29));
        assert_eq!(card.secret.borrow().chars(), 1);
        card.idle_clear(t0 + IDLE_CLEAR);
        assert!(card.secret.borrow().is_empty());
        assert_eq!(card.next_change(), None);
    }

    #[test]
    fn the_words_of_every_kind() {
        let id = PromptId(7);
        let _ = id;
        let confirm = words(&prompt(
            BtPromptKind::Confirm {
                passkey: "004242".into(),
            },
            true,
        ));
        assert_eq!(confirm.title, "Pair with JBL Flip 6");
        assert_eq!(confirm.code.as_deref(), Some("004 242"));
        assert_eq!((confirm.reject, confirm.accept), ("Cancel", Some("Pair")));
        let remote = words(&prompt(
            BtPromptKind::Confirm {
                passkey: "004242".into(),
            },
            false,
        ));
        assert_eq!(remote.title, "JBL Flip 6 wants to pair with this computer");
        assert_eq!((remote.reject, remote.accept), ("Reject", Some("Accept")));
        let authorize = words(&prompt(BtPromptKind::Authorize, false));
        assert_eq!(authorize.trust, Some("Accept and trust"));
        let service = words(&prompt(
            BtPromptKind::AuthorizeService {
                service: "audio playback".into(),
            },
            false,
        ));
        assert_eq!(service.title, "JBL Flip 6 wants to connect");
        assert_eq!(service.hint, "Allow JBL Flip 6 to use audio playback?");
        let display = words(&prompt(BtPromptKind::DisplayPin { pin: "0000".into() }, true));
        assert_eq!((display.code.as_deref(), display.accept), (Some("0000"), None));
        assert!(words(&prompt(BtPromptKind::EnterPin, true))
            .hint
            .contains("Press Enter"));
    }

    #[test]
    fn the_field_takes_what_the_kind_allows() {
        assert!(accepts(&BtPromptKind::EnterPasskey, '7', 5) && !accepts(&BtPromptKind::EnterPasskey, '7', 6));
        assert!(!accepts(&BtPromptKind::EnterPasskey, 'a', 0));
        assert!(accepts(&BtPromptKind::EnterPin, 'a', 15) && !accepts(&BtPromptKind::EnterPin, 'a', 16));
        assert!(!accepts(&BtPromptKind::EnterPin, ' ', 0));
        assert!(!accepts(&BtPromptKind::Authorize, '1', 0));
        assert_eq!(group("123456"), "123 456");
        assert_eq!(group("12"), "12");
    }
}
