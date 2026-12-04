//! Anchors (A13, 04 §2.2): the places on the panel's surfaces a test or a popup names by a stable
//! key, where they are and what they show.
//!
//! The components know what their widgets mean and the host knows where they were laid out, so
//! each side says its half: a [`ShellSource`] lists a surface's anchors ([`ShellSource::anchors`]:
//! the key, the widget or the whole surface, the text drawn, and the states only it knows, such as
//! `open` or `stale`), and the host finds their rectangles in the surface's last frame and adds
//! what its seat knows (`hover`, `pressed`, `focused`). [`ShellHost::widget_rect`] is the same
//! lookup for one widget: a popup anchors itself to its button with it (02 §8.2).
//!
//! Rectangles are output-local logical pixels, the same at every scale: a test turns them into
//! pointer positions (the in-process `PanelHarness`, the e2e `click_anchor`) and the
//! `panel-layout` test verb reports them (TEST.2). Only the bands that show on the output count,
//! so a toast hidden by a fullscreen window has no anchor.

use smithay::utils::Rectangle;

use super::{Band, ShellHost, ShellId, ShellSource};
use crate::{
    panel::Panel,
    state::Skarn,
    ui::kit::{Frame, Rect, WidgetId},
};

/// The states an anchor is in (04 §2.2's `state`). The host sets `hover`, `pressed` and `focused`
/// from its seat; the others are the source's.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct AnchorState {
    /// The pointer is on it.
    pub hover: bool,
    /// A button went down on it and is still down.
    pub pressed: bool,
    /// What it opens is open (the clock while its calendar shows).
    pub open: bool,
    /// It is the chosen one of a set (today in the calendar, the current workspace).
    pub selected: bool,
    pub disabled: bool,
    /// It shows data the helper has not confirmed since it restarted.
    pub stale: bool,
    /// It has the keyboard: the focused widget of the surface holding it.
    pub focused: bool,
}

impl AnchorState {
    /// The names of the states it is in, in 04 §2.2's order.
    pub fn names(&self) -> Vec<&'static str> {
        [
            (self.hover, "hover"),
            (self.pressed, "pressed"),
            (self.open, "open"),
            (self.selected, "selected"),
            (self.disabled, "disabled"),
            (self.stale, "stale"),
            (self.focused, "focused"),
        ]
        .into_iter()
        .filter_map(|(on, name)| on.then_some(name))
        .collect()
    }
}

/// An anchor as a source lists it: what it is called and what it is, not where.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnchorSpec {
    /// The stable key (04 §2.2: `launcher`, `pill:3`, `menu:item:2`, …).
    pub key: String,
    /// The widget it is; `None`: the whole surface (a popup, a toast, a tooltip).
    pub widget: Option<WidgetId>,
    /// The text drawn, if any; a password field's is its dot count, never the text.
    pub label: Option<String>,
    /// The states only the source knows (`open`, `selected`, `disabled`, `stale`); the host's
    /// own are added to these.
    pub state: AnchorState,
}

impl AnchorSpec {
    /// Widget `widget`, called `key`.
    pub fn widget(key: impl Into<String>, widget: WidgetId) -> AnchorSpec {
        AnchorSpec {
            key: key.into(),
            widget: Some(widget),
            label: None,
            state: AnchorState::default(),
        }
    }

    /// The whole surface, called `key`.
    pub fn surface(key: impl Into<String>) -> AnchorSpec {
        AnchorSpec {
            key: key.into(),
            widget: None,
            label: None,
            state: AnchorState::default(),
        }
    }

    /// With the text `label` drawn on it.
    pub fn label(self, label: impl Into<String>) -> AnchorSpec {
        AnchorSpec {
            label: Some(label.into()),
            ..self
        }
    }

    /// In the states `state` (the source's own).
    pub fn state(self, state: AnchorState) -> AnchorSpec {
        AnchorSpec { state, ..self }
    }
}

/// An anchor where it is (04 [KIT-anchors]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Anchor {
    pub key: String,
    /// Output-local logical pixels: the part of the widget that shows (cut to its scroll view and
    /// its card).
    pub rect: Rectangle<i32, smithay::utils::Logical>,
    pub label: Option<String>,
    pub state: AnchorState,
}

/// Where widget `widget` is in `frame` (card-local), if it is drawn: the union of its hit
/// rectangles, which are already cut to their scroll view, else (a label that takes no pointer)
/// of its primitives, each cut to its clip; cut to the card either way.
pub(super) fn widget_in(frame: &Frame, widget: WidgetId) -> Option<Rect> {
    let hits = frame
        .hits
        .iter()
        .filter(|hit| hit.id == widget)
        .map(|hit| hit.rect)
        .reduce(Rectangle::merge);
    let found = hits.or_else(|| {
        frame
            .prims
            .iter()
            .filter(|prim| prim.key().0 == widget)
            .filter_map(|prim| match prim.clip() {
                Some(clip) => prim.rect().intersection(clip),
                None => Some(prim.rect()),
            })
            .filter(|rect| !rect.is_empty())
            .reduce(Rectangle::merge)
    })?;
    found.intersection(frame.bounds()).filter(|rect| !rect.is_empty())
}

impl ShellHost {
    /// Where widget `widget` of surface `id` is (output-local logical), as last laid out: the
    /// anchor of a popup opened from it, and of a test's click. `None` when the surface is not
    /// placed yet or its frame does not draw the widget.
    pub fn widget_rect(&self, id: ShellId, widget: WidgetId) -> Option<Rect> {
        let surface = self.surfaces.get(&id)?;
        let at = surface.rect?.loc;
        let local = widget_in(&surface.laid.as_ref()?.frame, widget)?;
        Some(Rectangle::new(at + local.loc, local.size))
    }

    /// The anchors `source` lists for the surfaces that show on `output`, back to front (band by
    /// band, then in each band's stacking order), as last laid out. An anchor whose widget its
    /// surface's frame does not draw is left out, as are surfaces not laid out yet.
    pub fn anchors(&self, output: &str, source: &dyn ShellSource) -> Vec<Anchor> {
        let visible = self.visible(output);
        let holder = self.keyboard_holder();
        let bands = [Band::Wallpaper, Band::Bar, Band::Toast, Band::Popup, Band::Secure];
        let mut anchors = Vec::new();
        for band in bands.into_iter().filter(|band| visible.band(*band)) {
            for id in self.stack(band, output) {
                let surface = &self.surfaces[&id];
                let (Some(card), Some(laid)) = (surface.rect, surface.laid.as_ref()) else {
                    continue;
                };
                for spec in source.anchors(id) {
                    let mut state = spec.state;
                    let rect = match spec.widget {
                        None => card,
                        Some(widget) => {
                            let Some(local) = widget_in(&laid.frame, widget) else {
                                continue;
                            };
                            let seat = &surface.state;
                            state.hover |= seat.hover == Some(widget);
                            state.pressed |= seat.pressed == Some(widget);
                            state.focused |= holder == Some(id) && seat.focused == Some(widget);
                            Rectangle::new(card.loc + local.loc, local.size)
                        }
                    };
                    anchors.push(Anchor {
                        key: spec.key,
                        rect,
                        label: spec.label,
                        state,
                    });
                }
            }
        }
        anchors
    }
}

impl Panel {
    /// The anchors of `output` (04 [KIT-anchors]) as the surfaces were last laid out; the
    /// compositor's [`Skarn::panel_anchors`] lays out what is stale first.
    pub fn anchors(&self, output: &str) -> Vec<Anchor> {
        self.host.anchors(output, super::super::source(&self.stand_in, &self.ui))
    }
}

impl Skarn {
    /// The anchors of `output` as the next paint shows them: the stale surfaces are laid out
    /// first (the `panel-layout` verb, the harness's anchor helpers).
    pub fn panel_anchors(&mut self, output: &str) -> Vec<Anchor> {
        self.panel_ensure_layouts();
        self.panel.anchors(output)
    }
}
