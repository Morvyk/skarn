//! The audio mixer (03 §6.7, UX §7): the volume button on the bar, its popup with the tabs
//! **Mixer** and **Devices**, and the `volume` and `toggle-mute` actions (contract §1.4).
//!
//! The helper owns PipeWire (HLP.6): it publishes the sinks, sources, streams and cards as the
//! `audio` domain and writes the changes back; Skarn only shows its replica. What the mixer
//! draws is an [`AudioView`], built once when the domain changes, never from the model inside a
//! layout.
//!
//! # Volumes
//!
//! Volumes are the helper's cubic UI scale (1.0 is 100 %, as pavucontrol and wpctl show it). A
//! slider runs from 0 to `[panel.mixer] max_volume`; a wheel notch or a bar wheel moves it by
//! `step` points. A slider's value, the percentage beside it and the bar's caption are all derived
//! from one whole percentage ([`percent`]), so they always change together.
//!
//! Every change goes through the core's latest-wins controls ([`Intent::SetControl`], contract
//! A2: CORE.2's `Controls` is the one coalescer): at most one request per node is in flight, the
//! last value always lands, and for 250 ms after the release the control's own value is shown
//! rather than the helper's echo ([`World::controls`]), so a knob never jumps back. Changing a
//! volume unmutes, as the port's `Audio.setVolume` does.
//!
//! # The popup
//!
//! Mixer: the default output and input (mute, level, slider, and a dropdown of the devices that
//! makes the chosen one the default), then one row per stream with its app's icon, the device it
//! plays to and its own slider. Devices: one block per card with a dropdown of its profiles, Off
//! last. A card whose profile is Off has no sinks or sources (PipeWire removes them), and the
//! mixer leaves out any that linger. The dropdowns are the kit's menus below their buttons (§0.3's
//! Q9 in place of "expand in place"); the choice comes back to the [`Mixer`] component, which the
//! popup tells what it offered ([`OpenDropdown`]).

use std::{cell::RefCell, collections::BTreeMap, rc::Rc, sync::Arc, time::Duration};

use skarn_ipc::action::{AudioTarget, VolumeChange};
use skarn_panel_proto::{
    common::DomainSet,
    panel::{AudioNode, Availability, DeviceId, Domain, NodeId, NodeKind, Req, Service, ServiceState, StreamApp},
};
use smithay::{
    input::{keyboard::Keysym, pointer::CursorIcon},
    utils::{Logical, Size},
};
use tracing::debug;

use super::{
    bar::{BarItem, Slot, SlotPlace},
    component::{BarPaint, Component, Cx, Intent, PanelActivation, PanelPopup, PopupId, World},
    core::{model::PanelModel, ControlKey, ControlValue, ReplyTarget},
    desk::DeskView,
    host::{AnchorSpec, AnchorState, MouseButton},
    strings,
    theme::PanelText,
};
use crate::{
    decor::{IconSource, Rgba},
    panel::component::{OpenMenu, UiSurface},
    state::Skarn,
    ui::{
        kit::{
            faded, grow,
            layout::LayoutCx,
            measure::TextMeasure,
            rect,
            time::AnimState,
            widget_id,
            widgets::{
                dropdown::{dropdown, dropdown_choice, dropdown_menu, dropdown_place, DROPDOWN_HEIGHT},
                menu::{MenuModel, MenuOutcome, MenuStack},
                row::{
                    panel_button, panel_button_anim, ButtonContent, Label, PanelButton, PANEL_GLYPH_GAP, PANEL_PADDING,
                },
                scroll_view,
                slider::{knob_scale, slider, slider_value, slider_wheel, SliderSpec},
                tabs::{tab_cycle, tab_id, tabs, TAB_HEIGHT},
                Ctx,
            },
            Align, Font, Frame, HitOpts, Rect, WidgetId, LINE_HEIGHT_SCALE,
        },
        Activation, UiKey,
    },
};

// ---- glyphs and sizes ---------------------------------------------------------------------

/// The Nerd Font's volume glyphs (`nf-md-volume_off`, `_low`, `_high`), as the port's button.
const VOLUME_OFF: &str = "\u{f0581}";
const VOLUME_LOW: &str = "\u{f057f}";
const VOLUME_HIGH: &str = "\u{f057e}";
/// No audio at all (`nf-md-volume_variant_off`).
const VOLUME_NONE: &str = "\u{f0e08}";
/// The microphone and the muted microphone (`nf-md-microphone`, `_off`).
const MIC: &str = "\u{f036c}";
const MIC_OFF: &str = "\u{f036d}";
/// A playback stream's caption (`nf-md-headphones`).
const HEADPHONES: &str = "\u{f02cb}";

/// The glyph of a volume: muted, below 50 %, from 50 % (03 §6.7.2; the port's thresholds).
pub fn volume_glyph(volume: f32, mute: bool) -> &'static str {
    if mute {
        VOLUME_OFF
    } else if percent(volume) < 50 {
        VOLUME_LOW
    } else {
        VOLUME_HIGH
    }
}

/// The glyph of a source (or a capture stream).
fn mic_glyph(mute: bool) -> &'static str {
    if mute {
        MIC_OFF
    } else {
        MIC
    }
}

/// The popup's width (03 §6.7.3), the room inside it and between its sections.
pub const MIXER_WIDTH: i32 = 400;
const PAD: i32 = 12;
const SECTION_GAP: i32 = 12;
/// A master block: its header line, the slider and the dropdown under it.
const HEADER: i32 = 24;
const SLIDER: i32 = 20;
const LINE_GAP: i32 = 4;
/// A stream row: the 28 px icon, the name line, the caption line and the slider line.
const ICON: i32 = 28;
const ICON_GAP: i32 = 10;
const NAME_LINE: i32 = 18;
const CAPTION_LINE: i32 = 16;
const STREAM_SLIDER: i32 = 22;
const STREAM_ROW: i32 = NAME_LINE + CAPTION_LINE + STREAM_SLIDER;
const ROW_GAP: i32 = 10;
/// A device block: the 20 px icon and its description, then the profile dropdown.
const DEVICE_ICON: i32 = 20;
const DEVICE_LINE: i32 = 24;
const DEVICE_BLOCK: i32 = DEVICE_LINE + 6 + DROPDOWN_HEIGHT;
/// The percentage's room at a line's end.
const PERCENT_WIDTH: i32 = 48;
/// A line with nothing in it ("No apps playing audio", "Audio unavailable").
const EMPTY: i32 = 40;
/// The most a list (the streams, the devices) shows before it scrolls.
const LIST_MAX: i32 = 320;

/// The icon of a stream nothing else names (03 §6.7.3), and of a card without one.
const STREAM_ICON: &str = "audio-x-generic";
const CARD_ICON: &str = "audio-card";

/// The text that makes the bar's caption as wide as it gets.
const PERCENT_TEMPLATE: &str = "100%";

// ---- the view -----------------------------------------------------------------------------

/// A whole percentage of a cubic volume: what every label and slider shows.
pub fn percent(volume: f32) -> u32 {
    if volume.is_finite() && volume > 0.0 {
        (volume * 100.0).round() as u32
    } else {
        0
    }
}

/// A sink, source or stream as the mixer shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct NodeRow {
    pub id: NodeId,
    pub kind: NodeKind,
    /// A device's description; a stream's application.
    pub title: String,
    /// Cubic, `0.0 ..= 1.5`.
    pub volume: f32,
    pub mute: bool,
    /// A stream's `application.icon-name`.
    pub icon_name: Option<String>,
    /// A stream's application, for its window's icon.
    pub app: Option<StreamApp>,
    /// A stream's caption: the description of the device it plays to or records from.
    pub target: Option<String>,
}

impl NodeRow {
    fn of(node: &AudioNode) -> NodeRow {
        let app_name = node
            .app
            .as_ref()
            .map(|app| app.name.trim())
            .filter(|name| !name.is_empty());
        let title = match node.kind {
            NodeKind::Sink | NodeKind::Source => node.description.trim(),
            NodeKind::Playback | NodeKind::Capture => app_name.unwrap_or(node.description.trim()),
        };
        NodeRow {
            id: node.id,
            kind: node.kind,
            title: if title.is_empty() {
                node.name.clone()
            } else {
                title.to_owned()
            },
            volume: node.volume,
            mute: node.mute,
            icon_name: node.icon_name.clone().filter(|name| !name.trim().is_empty()),
            app: node.app.clone(),
            target: None,
        }
    }

    /// Whether it plays (a sink, a playback stream) rather than records.
    fn output(&self) -> bool {
        matches!(self.kind, NodeKind::Sink | NodeKind::Playback)
    }
}

/// A card as the Devices tab shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct DeviceRow {
    pub id: DeviceId,
    pub description: String,
    pub icon_name: String,
    /// The profiles its dropdown offers, by priority with Off last: (index, label).
    pub profiles: Vec<(u32, String)>,
    /// The active profile's place in `profiles`.
    pub active: Option<usize>,
    /// Its active profile is Off.
    pub off: bool,
}

/// What the mixer shows of the `audio` domain (see the module documentation).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AudioView {
    pub sinks: Vec<NodeRow>,
    pub sources: Vec<NodeRow>,
    /// Playback and capture streams, in the helper's order.
    pub streams: Vec<NodeRow>,
    pub devices: Vec<DeviceRow>,
    pub default_sink: Option<NodeId>,
    pub default_source: Option<NodeId>,
    /// The helper that published it is gone: shown, not usable, until it publishes again.
    pub stale: bool,
}

/// A profile's name that switches a card off (PipeWire's and PulseAudio's).
const OFF_PROFILE: &str = "off";

impl AudioView {
    /// The view of `model`'s `audio` domain: the nodes of a card whose profile is Off are left
    /// out, a stream's caption names the device it is linked to (else the default one).
    pub fn of(model: &PanelModel) -> AudioView {
        let devices: Vec<DeviceRow> = model
            .audio_devices()
            .map(|device| {
                let active = device.profiles.iter().find(|profile| profile.index == device.active);
                let off = active.is_some_and(|profile| profile.name == OFF_PROFILE);
                // The profiles that can be chosen, and the active one whatever it is.
                let profiles: Vec<(u32, String)> = device
                    .profiles
                    .iter()
                    .filter(|profile| {
                        profile.available != Availability::No
                            || profile.index == device.active
                            || profile.name == OFF_PROFILE
                    })
                    .map(|profile| {
                        let label = if profile.name == OFF_PROFILE {
                            strings::PROFILE_OFF.to_owned()
                        } else if profile.description.trim().is_empty() {
                            profile.name.clone()
                        } else {
                            profile.description.trim().to_owned()
                        };
                        (profile.index, label)
                    })
                    .collect();
                DeviceRow {
                    id: device.id,
                    description: if device.description.trim().is_empty() {
                        device.name.clone()
                    } else {
                        device.description.trim().to_owned()
                    },
                    icon_name: device
                        .icon_name
                        .clone()
                        .filter(|name| !name.trim().is_empty())
                        .unwrap_or_else(|| CARD_ICON.to_owned()),
                    active: profiles.iter().position(|(index, _)| *index == device.active),
                    profiles,
                    off,
                }
            })
            .collect();
        let off: Vec<DeviceId> = devices
            .iter()
            .filter(|device| device.off)
            .map(|device| device.id)
            .collect();
        let hidden = |node: &AudioNode| node.device.is_some_and(|id| off.contains(&id));
        let defaults = model.audio_defaults().copied().unwrap_or_default();
        let mut view = AudioView {
            devices,
            stale: model.domain(Domain::Audio).stale,
            ..AudioView::default()
        };
        let mut targets = Vec::new();
        for node in model.audio_nodes().filter(|node| !hidden(node)) {
            let row = NodeRow::of(node);
            match node.kind {
                NodeKind::Sink => view.sinks.push(row),
                NodeKind::Source => view.sources.push(row),
                NodeKind::Playback | NodeKind::Capture => {
                    targets.push(node.target);
                    view.streams.push(row);
                }
            }
        }
        view.default_sink = defaults.sink.filter(|id| view.sinks.iter().any(|node| node.id == *id));
        view.default_source = defaults
            .source
            .filter(|id| view.sources.iter().any(|node| node.id == *id));
        let described = |id: Option<NodeId>| {
            id.and_then(|id| model.audio_node(&id))
                .map(|node| NodeRow::of(node).title)
        };
        for (stream, target) in view.streams.iter_mut().zip(targets) {
            let fallback = if stream.output() {
                view.default_sink
            } else {
                view.default_source
            };
            stream.target = described(target).or_else(|| described(fallback));
        }
        view
    }

    /// The default sink (`AudioTarget::Output`) or source.
    pub fn default_of(&self, output: bool) -> Option<&NodeRow> {
        let (nodes, id) = if output {
            (&self.sinks, self.default_sink)
        } else {
            (&self.sources, self.default_source)
        };
        id.and_then(|id| nodes.iter().find(|node| node.id == id))
    }

    /// Node `id`, wherever it is listed.
    fn node(&self, id: NodeId) -> Option<&NodeRow> {
        self.sinks
            .iter()
            .chain(&self.sources)
            .chain(&self.streams)
            .find(|node| node.id == id)
    }
}

/// Whether the helper's audio cannot work at all (no PipeWire, switched off, …): "Audio
/// unavailable". A service not reported yet counts as working (the preview has none).
fn unavailable(world: &World) -> bool {
    !matches!(
        world.services.get(&Service::Audio),
        None | Some(ServiceState::Ready | ServiceState::Starting)
    )
}

/// Node `node`'s volume as shown: the control's own while it is held or echoing, else the
/// model's.
fn shown_volume(world: &World, node: &NodeRow) -> f32 {
    match world.controls.get(&ControlKey::Volume(node.id)) {
        Some(ControlValue::Volume(volume)) => *volume,
        _ => node.volume,
    }
}

/// The top of the sliders, on the cubic scale: `[panel.mixer] max_volume` / 100.
fn max_volume(world: &World) -> f32 {
    world.config.mixer.max_volume.max(1) as f32 / 100.0
}

/// A wheel notch, on the cubic scale: `[panel.mixer] step` / 100.
fn step(world: &World) -> f32 {
    world.config.mixer.step.max(1) as f32 / 100.0
}

/// `volume` on a whole percentage, as it is shown.
fn quantised(volume: f32) -> f32 {
    percent(volume) as f32 / 100.0
}

/// What a slider showing `volume` of `max` draws: the fraction of its whole percentage, so the
/// knob and the label move together.
fn fraction(volume: f32, max: f32) -> f32 {
    (quantised(volume) / max).clamp(0.0, 1.0)
}

/// The volume `change` makes of `current` (percentage points), within `0 ..= max`; a volume already
/// above `max` (set elsewhere) is not lowered by raising it, and lowering it counts down from
/// `max`, as the slider (which cannot show more) does: 130 % lowered by 5 is 95 %, not 125 %, so
/// a step down always lands on the scale the sliders show.
pub fn changed_volume(current: f32, change: VolumeChange, max: f32) -> f32 {
    let current = if current.is_finite() { current.max(0.0) } else { 0.0 };
    let volume = match change {
        VolumeChange::Raise(_) if current >= max => current,
        VolumeChange::Raise(n) => (current + f32::from(n) / 100.0).min(max),
        VolumeChange::Lower(n) => (current.min(max) - f32::from(n) / 100.0).max(0.0),
        VolumeChange::Set(n) => (f32::from(n) / 100.0).min(max),
    };
    quantised(volume)
}

/// What setting `node`'s volume to `volume` takes: unmuting it first (the port's
/// `Audio.setVolume`), then the control, held (`release`: set and let go, a notch or a key).
fn set_volume(node: &NodeRow, volume: f32, release: bool) -> Vec<Intent> {
    let key = ControlKey::Volume(node.id);
    let mut intents = Vec::new();
    if node.mute {
        intents.push(Intent::Helper {
            body: Req::SetMute {
                node: node.id,
                mute: false,
            },
            target: ReplyTarget::None,
        });
    }
    intents.push(Intent::SetControl {
        key,
        value: ControlValue::Volume(volume),
    });
    if release {
        intents.push(Intent::ReleaseControl(key));
    }
    intents
}

/// Toggles `node`'s mute.
fn toggle_mute(node: &NodeRow) -> Intent {
    Intent::Helper {
        body: Req::SetMute {
            node: node.id,
            mute: !node.mute,
        },
        target: ReplyTarget::None,
    }
}

/// How far from a knob at `fraction` of `track` a press at `x` is, when it landed on the knob (it
/// keeps that offset while dragging, so the value does not jump by up to half a knob under the
/// pointer); 0 anywhere else on the track, where the knob comes to the pointer.
fn grab_offset(spec: &SliderSpec, track: Rect, fraction: f32, x: f64) -> f64 {
    let travel = f64::from((track.size.w - spec.knob).max(1));
    let centre = f64::from(spec.knob) / 2.0 + f64::from(fraction.clamp(0.0, 1.0)) * travel;
    let offset = x - centre;
    if offset.abs() <= f64::from(spec.knob) / 2.0 {
        offset
    } else {
        0.0
    }
}

/// A notch of the wheel (`dy` down positive) on `node`: a step up or down, set and released.
fn wheel(world: &World, node: &NodeRow, dy: f64) -> Vec<Intent> {
    let max = max_volume(world);
    let spec = SliderSpec {
        step: step(world) / max,
        ..SliderSpec::new(0.0)
    };
    let from = fraction(shown_volume(world, node), max);
    let to = slider_wheel(&spec, from, dy);
    if to == from {
        return Vec::new();
    }
    set_volume(node, quantised(to * max), true)
}

/// A stream's icon (03 §6.7.3): its `application.icon-name`, else the icon of a window of its
/// process (its pid, then its ancestors: A29's), of its sandbox's app id, of a window of the app
/// its binary or name names, else `audio-x-generic`.
pub fn stream_icon(node: &NodeRow, desk: &DeskView) -> IconSource {
    let named = |name: &str| IconSource {
        name: Some(name.to_owned()),
        ..IconSource::default()
    };
    if let Some(name) = &node.icon_name {
        return named(name);
    }
    let window_icon = |window: &super::desk::TaskWindow| {
        desk.icons.get(&window.id).cloned().unwrap_or_else(|| IconSource {
            app_id: window.app_id.clone(),
            ..IconSource::default()
        })
    };
    if let Some(app) = &node.app {
        for pid in &app.pids {
            if let Some(window) = desk.windows.iter().find(|window| window.pid == Some(*pid)) {
                return window_icon(window);
            }
        }
        if let Some(app_id) = app.app_id.as_ref().filter(|id| !id.trim().is_empty()) {
            return IconSource {
                app_id: app_id.clone(),
                ..IconSource::default()
            };
        }
        let names = [app.binary.as_deref(), Some(app.name.as_str())];
        for name in names
            .into_iter()
            .flatten()
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            if let Some(window) = desk
                .windows
                .iter()
                .find(|window| window.app_id.eq_ignore_ascii_case(name))
            {
                return window_icon(window);
            }
        }
    }
    named(STREAM_ICON)
}

// ---- the button ---------------------------------------------------------------------------

/// The volume button's widget.
pub const MIXER: WidgetId = widget_id("bar/mixer");

/// What the popup offered in its open dropdown, for the choice that comes back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpenDropdown {
    /// The default output (or input) among these nodes.
    Default(Vec<NodeId>),
    /// A profile of card `device`, by index.
    Profile { device: DeviceId, indexes: Vec<u32> },
}

/// The volume button on the bar and what it opens (see the module documentation).
#[derive(Debug, Default)]
pub struct Mixer {
    view: Arc<AudioView>,
    /// What the open popup's dropdown offered: the popup sets it, the choice takes it.
    dropdown: Rc<RefCell<Option<OpenDropdown>>>,
}

/// What the button shows.
#[derive(Clone, Debug, PartialEq)]
enum Face {
    /// No audio, or no default output: the glyph in `subtext`, no percentage.
    Unavailable,
    Level {
        volume: f32,
        mute: bool,
        description: String,
    },
}

impl Mixer {
    fn face(&self, world: &World) -> Face {
        match self.view.default_of(true) {
            Some(sink) if !unavailable(world) => Face::Level {
                volume: quantised(shown_volume(world, sink)),
                mute: sink.mute,
                description: sink.title.clone(),
            },
            _ => Face::Unavailable,
        }
    }

    /// The default output, when it can be changed.
    fn usable_sink(&self, world: &World) -> Option<&NodeRow> {
        (!unavailable(world) && !self.view.stale)
            .then(|| self.view.default_of(true))
            .flatten()
    }
}

impl Component for Mixer {
    fn slot(&self) -> Slot {
        Slot::Mixer
    }

    fn bar_item(&self, cx: &Cx<'_>, measure: &mut TextMeasure<'_>) -> Option<BarItem> {
        // In a column the percentage goes under the glyph: as long as the two lines.
        if cx.theme.bar_vertical() {
            let fonts = [cx.theme.font(PanelText::Glyph), cx.theme.font(PanelText::Caption)];
            return Some(BarItem::Fixed(super::bar::stacked_length(fonts)));
        }
        // 12 + glyph + 4 + "100%" + 12 (03 §6.1): the widest percentage, so the button keeps its
        // width as the volume moves, and when there is none to show.
        let glyph = cx.theme.font(PanelText::Glyph).size.round() as i32;
        let caption = measure.width(PERCENT_TEMPLATE, cx.theme.font(PanelText::Caption));
        Some(BarItem::Fixed(
            PANEL_PADDING + glyph + PANEL_GLYPH_GAP + caption + PANEL_PADDING,
        ))
    }

    fn draw_bar(&self, cx: &Cx<'_>, place: &SlotPlace, paint: &mut BarPaint<'_>) {
        let theme = cx.theme;
        let glyph_font = theme.font(PanelText::Glyph);
        let caption_text;
        let content = match self.face(cx.world) {
            Face::Unavailable => ButtonContent::Glyph(Label::new(VOLUME_NONE, glyph_font).color(theme.subtext)),
            Face::Level { volume, mute, .. } => {
                caption_text = strings::volume_percent(percent(volume));
                let mut glyph = Label::new(volume_glyph(volume, mute), glyph_font);
                if self.view.stale {
                    glyph = glyph.color(theme.subtext);
                }
                ButtonContent::GlyphCaption {
                    glyph,
                    caption: Label::new(&caption_text, theme.font(PanelText::Caption)),
                }
            }
        };
        let mut button = PanelButton {
            open: cx.open == Some(MIXER),
            opts: HitOpts {
                tooltip: true,
                ..HitOpts::default()
            },
            vertical: paint.vertical,
            ..PanelButton::default()
        };
        let ctx = Ctx {
            theme: paint.kit,
            state: paint.state,
        };
        button.level = Some(panel_button_anim(paint.anim, &ctx, MIXER, &button, paint.now));
        panel_button(paint.frame, &ctx, MIXER, place.rect, &content, &button);
    }

    fn bar_anchors(&self, cx: &Cx<'_>) -> Vec<AnchorSpec> {
        let face = self.face(cx.world);
        let (label, mute) = match &face {
            Face::Unavailable => (String::new(), false),
            Face::Level { volume, mute, .. } => (strings::volume_percent(percent(*volume)), *mute),
        };
        vec![AnchorSpec::widget("mixer", MIXER).label(label).state(AnchorState {
            open: cx.open == Some(MIXER),
            // Muted.
            selected: mute,
            disabled: face == Face::Unavailable,
            stale: self.view.stale,
            ..AnchorState::default()
        })]
    }

    fn owns(&self, widget: WidgetId) -> bool {
        widget == MIXER
    }

    fn activate(&mut self, cx: &Cx<'_>, _widget: WidgetId, how: PanelActivation) -> Vec<Intent> {
        match how {
            PanelActivation::Click {
                button: MouseButton::Left,
                ..
            } => vec![Intent::TogglePopup {
                id: PopupId::Mixer,
                output: cx.output.to_owned(),
            }],
            PanelActivation::Click {
                button: MouseButton::Middle,
                ..
            } => self.usable_sink(cx.world).map(toggle_mute).into_iter().collect(),
            PanelActivation::Wheel { dy, .. } => match self.usable_sink(cx.world) {
                Some(sink) => wheel(cx.world, sink, dy),
                None => Vec::new(),
            },
            _ => Vec::new(),
        }
    }

    fn tooltip(&self, cx: &Cx<'_>, _widget: WidgetId) -> Option<String> {
        Some(match self.face(cx.world) {
            Face::Unavailable => strings::AUDIO_UNAVAILABLE.to_owned(),
            Face::Level {
                volume,
                mute,
                description,
            } => strings::mixer_tooltip(percent(volume), mute, &description),
        })
    }

    fn model_changed(&mut self, model: &PanelModel, world: &World) -> bool {
        // The domain changed, or a control's echo window ended (the core marks it as audio).
        if !world.changed.contains(DomainSet::AUDIO) {
            return false;
        }
        let view = AudioView::of(model);
        if *self.view != view {
            self.view = Arc::new(view);
        }
        true
    }

    fn popup(&mut self, id: &PopupId, _cx: &Cx<'_>) -> Option<Box<dyn PanelPopup>> {
        if *id != PopupId::Mixer {
            return None;
        }
        self.dropdown.replace(None);
        Some(Box::new(MixerPopup::new(self.view.clone(), self.dropdown.clone())))
    }

    fn button_of(&self, id: &PopupId) -> Option<WidgetId> {
        (*id == PopupId::Mixer).then_some(MIXER)
    }

    fn menu_outcome(&mut self, owner: &PopupId, outcome: MenuOutcome, _cx: &Cx<'_>) -> Vec<Intent> {
        if *owner != PopupId::Mixer || matches!(outcome, MenuOutcome::Opened(_)) {
            return Vec::new();
        }
        let offered = self.dropdown.replace(None);
        let (Some(offered), Some(chosen)) = (offered, dropdown_choice(&outcome)) else {
            return Vec::new();
        };
        let body = match offered {
            OpenDropdown::Default(nodes) => nodes.get(chosen).map(|node| Req::SetDefault { node: *node }),
            OpenDropdown::Profile { device, indexes } => indexes
                .get(chosen)
                .map(|index| Req::SetProfile { device, index: *index }),
        };
        body.map(|body| Intent::Helper {
            body,
            target: ReplyTarget::None,
        })
        .into_iter()
        .collect()
    }
}

// ---- the popup ----------------------------------------------------------------------------

/// The tabs.
const TABS: WidgetId = widget_id("mixer/tabs");
const TAB_MIXER: usize = 0;
const TAB_DEVICES: usize = 1;
/// The popup's background.
const BACKGROUND: WidgetId = widget_id("mixer/background");
/// The two master blocks' dropdowns.
const SINKS: WidgetId = widget_id("mixer/sinks");
const SOURCES: WidgetId = widget_id("mixer/sources");
/// The scrolling lists.
const STREAMS: WidgetId = widget_id("mixer/streams");
const DEVICES: WidgetId = widget_id("mixer/devices");
/// The divider and the lines with nothing in them.
const TEXT: WidgetId = widget_id("mixer/text");

/// The parts of each node (or card), made its own by [`part_of`]: the mute toggle, the slider, the
/// percentage and a card's profile dropdown.
const MUTE: WidgetId = widget_id("mixer/mute");
const SLIDERS: WidgetId = widget_id("mixer/slider");
const LABELS: WidgetId = widget_id("mixer/label");
const PROFILES: WidgetId = widget_id("mixer/profile");

/// The widget of `part` of node (or card) `id`: the part's id hashed on with the serial, as the
/// tabs' ids are (PipeWire never reuses a serial).
fn part_of(part: WidgetId, id: u64) -> WidgetId {
    tab_id(part, id as usize)
}

/// What a widget of the popup is, as last laid out.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Part {
    Tab(usize),
    Mute(NodeId),
    /// A slider and its width.
    Slider(NodeId, i32),
    Defaults {
        output: bool,
    },
    Profile(DeviceId),
}

/// The popup (see the module documentation). It opens on Mixer every time (03 C19).
#[derive(Debug)]
pub struct MixerPopup {
    view: Arc<AudioView>,
    tab: usize,
    dropdown: Rc<RefCell<Option<OpenDropdown>>>,
    /// The widgets as last laid out: what an activation names.
    parts: RefCell<BTreeMap<WidgetId, Part>>,
    /// The sliders' knobs (L26: the owner tweens them; a layout takes `&self`).
    anim: RefCell<AnimState>,
    /// The node whose slider is being dragged, and how far from the knob's centre the pointer took
    /// hold of it (0 when it landed on the track): the knob follows the pointer at that offset
    /// instead of jumping under it.
    dragging: Option<(NodeId, f64)>,
}

/// The height of a line of `font`.
fn line(font: Font) -> i32 {
    (font.size * LINE_HEIGHT_SCALE).ceil().max(1.0) as i32
}

/// A line of `font` centred in the band `y .. y + h`, `w` wide from `x`.
fn line_rect(x: i32, y: i32, w: i32, h: i32, font: Font) -> Rect {
    let line = line(font);
    rect(x, y + (h - line) / 2, w.max(0), line)
}

/// A glyph button (a mute toggle) `id` in `r`: the glyph centred, the hover highlight and the
/// focus ring; inert when not `enabled`.
fn glyph_button(frame: &mut Frame, ctx: &Ctx<'_>, id: WidgetId, r: Rect, glyph: Label<'_>, enabled: bool) {
    let theme = ctx.theme;
    let off = Rgba::rgba(0, 0, 0, 0);
    let radius = theme.control_radius as f32;
    let hovered = enabled && ctx.state.hover == Some(id);
    let focused = enabled && ctx.state.focus_visible && ctx.state.focused == Some(id);
    frame.fill(
        (id, 0),
        grow(r, 2),
        if focused { theme.accent } else { off },
        [radius + 2.0; 4],
    );
    let pressed = hovered && ctx.state.pressed == Some(id);
    frame.fill(
        (id, 1),
        r,
        if hovered { theme.hover_overlay(pressed) } else { off },
        [radius; 4],
    );
    let opacity = if enabled { 1.0 } else { 0.4 };
    frame.text(
        (id, 2),
        line_rect(r.loc.x, r.loc.y, r.size.w, r.size.h, glyph.font),
        glyph.text,
        glyph.font,
        faded(glyph.color.unwrap_or(theme.text), opacity),
        Align::Centre,
    );
    if enabled {
        frame.hit(id, r, CursorIcon::Pointer);
        frame.stop(id, r);
    }
}

/// Where a layout draws: the frame, the widget context, the component's view of the world, the
/// layout's time and whether the controls work.
struct Draw<'a, 'f> {
    frame: &'f mut Frame,
    ctx: Ctx<'a>,
    cx: &'a Cx<'a>,
    now: Duration,
    usable: bool,
}

impl MixerPopup {
    fn new(view: Arc<AudioView>, dropdown: Rc<RefCell<Option<OpenDropdown>>>) -> MixerPopup {
        MixerPopup {
            view,
            tab: TAB_MIXER,
            dropdown,
            parts: RefCell::default(),
            anim: RefCell::default(),
            dragging: None,
        }
    }

    /// The master blocks' height: the header, the slider and the dropdown.
    fn master_height() -> i32 {
        HEADER + LINE_GAP + SLIDER + LINE_GAP + DROPDOWN_HEIGHT
    }

    /// The streams' (or the devices') content height.
    fn list_height(&self) -> i32 {
        let (count, row) = match self.tab {
            TAB_MIXER => (self.view.streams.len() as i32, STREAM_ROW),
            _ => (self.view.devices.len() as i32, DEVICE_BLOCK),
        };
        if count == 0 {
            EMPTY
        } else {
            count * row + (count - 1) * ROW_GAP
        }
    }

    /// The height of the tab shown, `unavailable` or not.
    fn height(&self, unavailable: bool) -> i32 {
        let top = PAD + TAB_HEIGHT + SECTION_GAP;
        let body = if unavailable {
            EMPTY
        } else {
            let list = self.list_height().min(LIST_MAX);
            match self.tab {
                TAB_MIXER => 2 * Self::master_height() + 2 * SECTION_GAP + 1 + SECTION_GAP + list,
                _ => list,
            }
        };
        top + body + PAD
    }

    /// A slider for `node` in `r`, its knob tweened, its width remembered.
    fn slider(&self, draw: &mut Draw<'_, '_>, node: &NodeRow, r: Rect) {
        let id = part_of(SLIDERS, node.id.0);
        let max = max_volume(draw.cx.world);
        let scale = knob_scale(&mut self.anim.borrow_mut(), &draw.ctx, id, draw.now);
        let spec = SliderSpec {
            enabled: draw.usable,
            step: step(draw.cx.world) / max,
            knob_scale: Some(scale),
            ..SliderSpec::new(fraction(shown_volume(draw.cx.world, node), max))
        };
        slider(draw.frame, &draw.ctx, id, r, &spec);
        self.parts.borrow_mut().insert(id, Part::Slider(node.id, r.size.w));
    }

    /// A mute toggle for `node` in `r`.
    fn mute(&self, draw: &mut Draw<'_, '_>, node: &NodeRow, r: Rect) {
        let theme = draw.cx.theme;
        let id = part_of(MUTE, node.id.0);
        let glyph = if node.output() {
            volume_glyph(shown_volume(draw.cx.world, node), node.mute)
        } else {
            mic_glyph(node.mute)
        };
        let mut label = Label::new(glyph, theme.font(PanelText::GlyphSmall));
        if node.mute {
            label = label.color(theme.subtext);
        }
        glyph_button(draw.frame, &draw.ctx, id, r, label, draw.usable);
        self.parts.borrow_mut().insert(id, Part::Mute(node.id));
    }

    /// A node's percentage, right-aligned against `right`.
    fn percentage(draw: &mut Draw<'_, '_>, node: &NodeRow, right: i32, y: i32, h: i32) {
        let theme = draw.cx.theme;
        let font = theme.font(PanelText::Body);
        let text = strings::volume_percent(percent(shown_volume(draw.cx.world, node)));
        draw.frame.text(
            (part_of(LABELS, node.id.0), 0),
            line_rect(right - PERCENT_WIDTH, y, PERCENT_WIDTH, h, font),
            &text,
            font,
            theme.subtext,
            Align::End,
        );
    }

    /// The Output (or Input) block at `y`: the mute toggle, its title and percentage, the slider,
    /// then the dropdown of the devices.
    fn master(&self, draw: &mut Draw<'_, '_>, output: bool, y: i32, width: i32) {
        let theme = draw.cx.theme;
        let inner = width - 2 * PAD;
        let (title, nodes, list) = if output {
            (strings::OUTPUT, &self.view.sinks, SINKS)
        } else {
            (strings::INPUT, &self.view.sources, SOURCES)
        };
        let default = self.view.default_of(output);
        let strong = theme.font(PanelText::Strong);
        let title_x = PAD + HEADER + 8;
        let title_w = inner - HEADER - 8 - PERCENT_WIDTH;
        draw.frame.text(
            (list, 1),
            line_rect(title_x, y, title_w, HEADER, strong),
            title,
            strong,
            theme.text,
            Align::Start,
        );
        let slider_r = rect(PAD, y + HEADER + LINE_GAP, inner, SLIDER);
        match default {
            Some(node) => {
                self.mute(draw, node, rect(PAD, y, HEADER, HEADER));
                Self::percentage(draw, node, PAD + inner, y, HEADER);
                self.slider(draw, node, slider_r);
            }
            None => {
                // Nothing to show a level of: an empty track, inert.
                let spec = SliderSpec {
                    enabled: false,
                    ..SliderSpec::new(0.0)
                };
                slider(
                    draw.frame,
                    &draw.ctx,
                    part_of(TEXT, 10 + u64::from(output)),
                    slider_r,
                    &spec,
                );
            }
        }
        let current = default.map_or(
            if output {
                strings::NO_OUTPUTS
            } else {
                strings::NO_INPUTS
            },
            |node| node.title.as_str(),
        );
        let dropdown_r = rect(PAD, slider_r.loc.y + SLIDER + LINE_GAP, inner, DROPDOWN_HEIGHT);
        dropdown(
            draw.frame,
            &draw.ctx,
            list,
            dropdown_r,
            current,
            false,
            draw.usable && !nodes.is_empty(),
        );
        self.parts.borrow_mut().insert(list, Part::Defaults { output });
    }

    /// A stream's row at `y` (03 §6.7.3): its icon, name and percentage, the device it plays to,
    /// its mute toggle and slider.
    fn stream(&self, draw: &mut Draw<'_, '_>, node: &NodeRow, y: i32, width: i32) {
        let theme = draw.cx.theme;
        let key = node.id.0;
        let icon = stream_icon(node, draw.cx.desk);
        draw.frame.icon(
            (part_of(STREAMS, key), 0),
            rect(PAD, y + (NAME_LINE + CAPTION_LINE - ICON) / 2, ICON, ICON),
            &icon,
        );
        let x = PAD + ICON + ICON_GAP;
        let w = width - PAD - x;
        let body = theme.font(PanelText::Body);
        draw.frame.text(
            (part_of(STREAMS, key), 1),
            line_rect(x, y, w - PERCENT_WIDTH, NAME_LINE, body),
            &node.title,
            body,
            theme.text,
            Align::Start,
        );
        Self::percentage(draw, node, x + w, y, NAME_LINE);
        let caption = theme.font(PanelText::Caption);
        let glyph = if node.output() { HEADPHONES } else { MIC };
        let target = format!("{glyph}  {}", node.target.as_deref().unwrap_or_default());
        draw.frame.text(
            (part_of(STREAMS, key), 2),
            line_rect(x, y + NAME_LINE, w, CAPTION_LINE, caption),
            &target,
            caption,
            theme.subtext,
            Align::Start,
        );
        let slider_y = y + NAME_LINE + CAPTION_LINE;
        self.mute(draw, node, rect(x, slider_y, STREAM_SLIDER, STREAM_SLIDER));
        let slider_x = x + STREAM_SLIDER + 6;
        self.slider(draw, node, rect(slider_x, slider_y, x + w - slider_x, STREAM_SLIDER));
    }

    /// A card's block at `y`: its icon and description, then its profiles' dropdown.
    fn device(&self, draw: &mut Draw<'_, '_>, device: &DeviceRow, y: i32, width: i32) {
        let theme = draw.cx.theme;
        let key = device.id.0;
        let inner = width - 2 * PAD;
        let icon = IconSource {
            name: Some(device.icon_name.clone()),
            ..IconSource::default()
        };
        draw.frame.icon(
            (part_of(DEVICES, key), 0),
            rect(PAD, y + (DEVICE_LINE - DEVICE_ICON) / 2, DEVICE_ICON, DEVICE_ICON),
            &icon,
        );
        let body = theme.font(PanelText::Body);
        let x = PAD + DEVICE_ICON + 8;
        draw.frame.text(
            (part_of(DEVICES, key), 1),
            line_rect(x, y, PAD + inner - x, DEVICE_LINE, body),
            &device.description,
            body,
            if device.off { theme.subtext } else { theme.text },
            Align::Start,
        );
        let id = part_of(PROFILES, key);
        let current = device
            .active
            .and_then(|at| device.profiles.get(at))
            .map_or("", |(_, label)| label.as_str());
        dropdown(
            draw.frame,
            &draw.ctx,
            id,
            rect(PAD, y + DEVICE_LINE + 6, inner, DROPDOWN_HEIGHT),
            current,
            false,
            draw.usable && !device.profiles.is_empty(),
        );
        self.parts.borrow_mut().insert(id, Part::Profile(device.id));
    }

    /// A line of `text` with nothing else in it, at `y`.
    fn empty_line(draw: &mut Draw<'_, '_>, part: u8, text: &str, y: i32, width: i32) {
        let theme = draw.cx.theme;
        let font = theme.font(PanelText::Body);
        draw.frame.text(
            (TEXT, part),
            line_rect(PAD, y, width - 2 * PAD, EMPTY, font),
            text,
            font,
            theme.subtext,
            Align::Centre,
        );
    }

    /// The node an activation of a slider or a mute toggle names, as the view has it now.
    fn node(&self, id: NodeId) -> Option<&NodeRow> {
        self.view.node(id)
    }

    /// The dropdown of `part`: its menu, and what it offers for the choice to come back.
    fn open_dropdown(&self, part: Part, widget: WidgetId) -> Option<Intent> {
        let (labels, current, offered): (Vec<String>, Option<usize>, OpenDropdown) = match part {
            Part::Defaults { output } => {
                let nodes = if output { &self.view.sinks } else { &self.view.sources };
                let default = if output {
                    self.view.default_sink
                } else {
                    self.view.default_source
                };
                (
                    nodes.iter().map(|node| node.title.clone()).collect(),
                    nodes.iter().position(|node| Some(node.id) == default),
                    OpenDropdown::Default(nodes.iter().map(|node| node.id).collect()),
                )
            }
            Part::Profile(device) => {
                let device = self.view.devices.iter().find(|row| row.id == device)?;
                (
                    device.profiles.iter().map(|(_, label)| label.clone()).collect(),
                    device.active,
                    OpenDropdown::Profile {
                        device: device.id,
                        indexes: device.profiles.iter().map(|(index, _)| *index).collect(),
                    },
                )
            }
            _ => return None,
        };
        if labels.is_empty() {
            return None;
        }
        self.dropdown.replace(Some(offered));
        Some(Intent::Dropdown {
            owner: PopupId::Mixer,
            widget,
            model: dropdown_menu(&labels, current, MIXER_WIDTH - 2 * PAD),
        })
    }
}

impl PanelPopup for MixerPopup {
    fn id(&self) -> PopupId {
        PopupId::Mixer
    }

    fn size(&self, cx: &Cx<'_>, _lcx: &mut LayoutCx<'_, '_>) -> Size<i32, Logical> {
        (MIXER_WIDTH, self.height(unavailable(cx.world))).into()
    }

    fn layout(&self, cx: &Cx<'_>, size: Size<i32, Logical>, lcx: &mut LayoutCx<'_, '_>) -> Frame {
        let theme = cx.theme;
        let mut frame = Frame::new(size);
        frame.fill((BACKGROUND, 0), frame.bounds(), theme.popup, [8.0; 4]);
        self.parts.borrow_mut().clear();
        let ctx = Ctx {
            theme: lcx.theme,
            state: lcx.state,
        };
        let width = size.w;
        let tab_rects = tabs(
            &mut frame,
            &ctx,
            TABS,
            rect(PAD, PAD, width - 2 * PAD, TAB_HEIGHT),
            &[strings::MIXER_TAB, strings::DEVICES_TAB],
            self.tab,
        );
        for index in 0..tab_rects.len() {
            self.parts.borrow_mut().insert(tab_id(TABS, index), Part::Tab(index));
        }
        let unavailable = unavailable(cx.world);
        let mut draw = Draw {
            frame: &mut frame,
            ctx,
            cx,
            now: lcx.now,
            usable: !self.view.stale && !unavailable,
        };
        let mut y = PAD + TAB_HEIGHT + SECTION_GAP;
        if unavailable {
            Self::empty_line(&mut draw, 0, strings::AUDIO_UNAVAILABLE, y, width);
        } else if self.tab == TAB_MIXER {
            self.master(&mut draw, true, y, width);
            y += Self::master_height() + SECTION_GAP;
            self.master(&mut draw, false, y, width);
            y += Self::master_height() + SECTION_GAP;
            draw.frame
                .fill((TEXT, 1), rect(PAD, y, width - 2 * PAD, 1), theme.divider, [0.0; 4]);
            y += 1 + SECTION_GAP;
            if self.view.streams.is_empty() {
                Self::empty_line(&mut draw, 2, strings::NO_STREAMS, y, width);
            } else {
                let content = self.list_height();
                let viewport = rect(0, y, width, (size.h - y - PAD).max(0));
                let ctx = draw.ctx;
                let (frame, cx, now, usable) = (&mut *draw.frame, draw.cx, draw.now, draw.usable);
                scroll_view(frame, &ctx, STREAMS, viewport, content, |frame, top| {
                    let mut draw = Draw {
                        frame,
                        ctx,
                        cx,
                        now,
                        usable,
                    };
                    let mut row_y = top;
                    for node in &self.view.streams {
                        if row_y + STREAM_ROW > viewport.loc.y && row_y < viewport.loc.y + viewport.size.h {
                            self.stream(&mut draw, node, row_y, width);
                        }
                        row_y += STREAM_ROW + ROW_GAP;
                    }
                });
            }
        } else if self.view.devices.is_empty() {
            Self::empty_line(&mut draw, 3, strings::NO_DEVICES, y, width);
        } else {
            let content = self.list_height();
            let viewport = rect(0, y, width, (size.h - y - PAD).max(0));
            let ctx = draw.ctx;
            let (frame, cx, now, usable) = (&mut *draw.frame, draw.cx, draw.now, draw.usable);
            scroll_view(frame, &ctx, DEVICES, viewport, content, |frame, top| {
                let mut draw = Draw {
                    frame,
                    ctx,
                    cx,
                    now,
                    usable,
                };
                let mut block_y = top;
                for device in &self.view.devices {
                    if block_y + DEVICE_BLOCK > viewport.loc.y && block_y < viewport.loc.y + viewport.size.h {
                        self.device(&mut draw, device, block_y, width);
                    }
                    block_y += DEVICE_BLOCK + ROW_GAP;
                }
            });
        }
        // The knobs of sliders no longer drawn stop tweening.
        let parts = self.parts.borrow();
        self.anim.borrow_mut().retain(|(id, _)| parts.contains_key(&id));
        frame
    }

    fn activate(&mut self, cx: &Cx<'_>, widget: WidgetId, how: PanelActivation) -> Vec<Intent> {
        let Some(part) = self.parts.borrow().get(&widget).copied() else {
            return Vec::new();
        };
        let pressed = matches!(
            how,
            PanelActivation::Click {
                button: MouseButton::Left,
                ..
            } | PanelActivation::Key(Activation::Enter | Activation::Space)
        );
        if let Part::Tab(index) = part {
            if pressed {
                self.tab = index;
            }
            return Vec::new();
        }
        // A drag that ends lets go of its control whatever the audio is doing: an end dropped
        // because the view went stale would leave the control held for good (showing its own
        // value, never the model's) and the next drag with the last one's grab.
        if let (Part::Slider(node, _), PanelActivation::DragEnd) = (part, how) {
            debug!("mixer: the drag of node {} ended, its control is let go", node.0);
            self.dragging = None;
            return vec![Intent::ReleaseControl(ControlKey::Volume(node))];
        }
        if self.view.stale || unavailable(cx.world) {
            return Vec::new();
        }
        match (part, how) {
            (Part::Mute(node), _) if pressed => self.node(node).map(toggle_mute).into_iter().collect(),
            (Part::Slider(node, width), PanelActivation::DragStart { x, .. } | PanelActivation::DragMove { x, .. }) => {
                let starting = matches!(how, PanelActivation::DragStart { .. });
                // A move with no drag begun (or ended) sets nothing: only a press starts a drag,
                // so a stray motion cannot take the volume from the pointer after the release.
                if !starting && self.dragging.map(|(dragged, _)| dragged) != Some(node) {
                    return Vec::new();
                }
                let Some(row) = self.node(node).cloned() else {
                    return Vec::new();
                };
                let max = max_volume(cx.world);
                let spec = SliderSpec::new(0.0);
                let track = rect(0, 0, width, SLIDER);
                if starting {
                    let at = fraction(shown_volume(cx.world, &row), max);
                    self.dragging = Some((node, grab_offset(&spec, track, at, x)));
                    debug!("mixer: a drag of node {} starts at {x:.1}, its knob at {at:.3}", node.0);
                }
                let grab = self.dragging.map_or(0.0, |(_, grab)| grab);
                let value = slider_value(track, &spec, x - grab);
                let mut intents = set_volume(&row, quantised(value * max), false);
                if !starting {
                    // Unmuted as the drag started.
                    intents.retain(|intent| matches!(intent, Intent::SetControl { .. }));
                }
                intents
            }
            (Part::Slider(node, _) | Part::Mute(node), PanelActivation::Wheel { dy, .. }) => match self.node(node) {
                Some(row) => wheel(cx.world, row, dy),
                None => Vec::new(),
            },
            (Part::Defaults { .. } | Part::Profile(_), _) if pressed => {
                self.open_dropdown(part, widget).into_iter().collect()
            }
            _ => Vec::new(),
        }
    }

    fn key(&mut self, _cx: &Cx<'_>, key: &UiKey) -> (bool, Vec<Intent>) {
        // Ctrl+Tab and Ctrl+Shift+Tab switch the tabs (02 §12.2).
        let tab = matches!(key.modified, Keysym::Tab | Keysym::ISO_Left_Tab);
        if tab && key.mods.ctrl {
            let forward = !key.mods.shift && key.modified == Keysym::Tab;
            self.tab = tab_cycle(self.tab, 2, forward);
            return (true, Vec::new());
        }
        (false, Vec::new())
    }

    fn model_changed(&mut self, model: &PanelModel, world: &World) -> bool {
        if !world.changed.contains(DomainSet::AUDIO) {
            return false;
        }
        let view = AudioView::of(model);
        if *self.view != view {
            self.view = Arc::new(view);
        }
        true
    }

    fn anchors(&self, cx: &Cx<'_>) -> Vec<AnchorSpec> {
        let mut anchors = vec![AnchorSpec::surface("mixer")];
        for (index, name) in [(TAB_MIXER, "mixer:tab:mixer"), (TAB_DEVICES, "mixer:tab:devices")] {
            anchors.push(AnchorSpec::widget(name, tab_id(TABS, index)).state(AnchorState {
                selected: self.tab == index,
                ..AnchorState::default()
            }));
        }
        if unavailable(cx.world) {
            return anchors;
        }
        let node_anchors = |key: &str, node: &NodeRow, anchors: &mut Vec<AnchorSpec>| {
            let level = strings::volume_percent(percent(shown_volume(cx.world, node)));
            let state = AnchorState {
                selected: node.mute,
                stale: self.view.stale,
                ..AnchorState::default()
            };
            anchors.push(
                AnchorSpec::widget(format!("{key}:slider"), part_of(SLIDERS, node.id.0))
                    .label(level)
                    .state(state),
            );
            anchors.push(AnchorSpec::widget(format!("{key}:mute"), part_of(MUTE, node.id.0)).state(state));
        };
        if self.tab == TAB_MIXER {
            for (output, key, list) in [(true, "mixer:output", SINKS), (false, "mixer:input", SOURCES)] {
                let default = self.view.default_of(output);
                anchors.push(AnchorSpec::widget(key, list).label(default.map_or("", |node| node.title.as_str())));
                if let Some(node) = default {
                    node_anchors(key, node, &mut anchors);
                }
            }
            for node in &self.view.streams {
                let key = format!("mixer:stream:{}", node.id.0);
                anchors.push(
                    AnchorSpec::widget(key.clone(), part_of(SLIDERS, node.id.0)).label(format!(
                        "{} · {}",
                        node.title,
                        node.target.as_deref().unwrap_or_default()
                    )),
                );
                node_anchors(&key, node, &mut anchors);
            }
        } else {
            for device in &self.view.devices {
                let current = device
                    .active
                    .and_then(|at| device.profiles.get(at))
                    .map_or(String::new(), |(_, label)| label.clone());
                anchors.push(
                    AnchorSpec::widget(format!("mixer:device:{}", device.id.0), part_of(PROFILES, device.id.0))
                        .label(format!("{} · {current}", device.description))
                        .state(AnchorState {
                            disabled: device.off,
                            ..AnchorState::default()
                        }),
                );
            }
        }
        anchors
    }

    fn next_change(&self, now: Duration) -> Option<Duration> {
        self.anim
            .borrow()
            .running(now)
            .then_some(now + Duration::from_millis(1))
    }

    fn closed(&mut self, _cx: &Cx<'_>) -> Vec<Intent> {
        // A drag cut short by the popup closing lets go of its control.
        self.dragging
            .take()
            .map(|(node, _)| Intent::ReleaseControl(ControlKey::Volume(node)))
            .into_iter()
            .collect()
    }
}

// ---- the actions and the intents ----------------------------------------------------------

/// Why `volume` or `toggle-mute` found nothing to act on: no panel, no helper, no working audio,
/// or no default device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NoAudio;

impl Skarn {
    /// What the latest-wins controls show instead of the model's values, for [`World::controls`]:
    /// every audio node's volume and every player's position that is held or echoing.
    pub(crate) fn panel_controls_shown(&self) -> BTreeMap<ControlKey, ControlValue> {
        let core = &self.panel.core;
        let volumes = core.model.audio_nodes().map(|node| ControlKey::Volume(node.id));
        let seeks = core.model.players().map(|player| ControlKey::Seek(player.id));
        volumes
            .chain(seeks)
            .filter_map(|key| core.control_shown(key).map(|value| (key, value)))
            .collect()
    }

    /// [`Intent::SetControl`] (`Some`) or [`Intent::ReleaseControl`] (`None`): the core's control,
    /// then what the components show of it at once, not at the helper's echo.
    pub(crate) fn panel_ui_set_control(&mut self, key: ControlKey, value: Option<ControlValue>) {
        match value {
            Some(value) => self.panel_set_control(key, value),
            None => self.panel_release_control(key),
        }
        let controls = self.panel_controls_shown();
        let panel = &mut self.panel;
        let ui = &mut panel.ui;
        if ui.world.controls != controls {
            ui.world.controls = controls;
            ui.bump_bars(&mut panel.host);
            if let Some(id) = ui.popup.as_ref().map(|open| open.id) {
                ui.bump(&mut panel.host, id);
            }
        }
    }

    /// [`Intent::Dropdown`]: `model` as `owner`'s menu below `widget` of the open popup, a child of
    /// the popup (02 §12.5). Nothing opens when the popup or the widget is gone.
    pub(crate) fn panel_open_dropdown(&mut self, owner: &PopupId, widget: WidgetId, model: MenuModel) {
        let Some((popup, output)) = self.panel.ui.popup.as_ref().map(|open| (open.id, open.output.clone())) else {
            return;
        };
        let Some(anchor) = self.panel.host.widget_rect(popup, widget) else {
            return;
        };
        let Some(component) = self
            .panel
            .ui
            .components
            .iter()
            .position(|component| component.button_of(owner).is_some())
        else {
            return;
        };
        let now: Duration = self.clock.now().into();
        let stack = MenuStack::open(
            &mut self.panel.host,
            model,
            dropdown_place(anchor),
            &output,
            Some(popup),
            now,
        );
        let ui = &mut self.panel.ui;
        for level in stack.levels() {
            ui.surfaces.insert(level, UiSurface::Menu);
        }
        ui.menus.push(OpenMenu {
            owner: component,
            popup: owner.clone(),
            output,
            stack,
        });
    }

    /// The default sink (`output`) or source, when the helper's audio works.
    fn panel_default_node(&self, target: AudioTarget) -> Result<NodeRow, NoAudio> {
        let core = &self.panel.core;
        if !self.panel.enabled || !core.connected() {
            return Err(NoAudio);
        }
        if !matches!(core.services.get(&Service::Audio), Some(ServiceState::Ready)) {
            return Err(NoAudio);
        }
        if core.model.domain(Domain::Audio).stale {
            return Err(NoAudio);
        }
        let defaults = core.model.audio_defaults().copied().unwrap_or_default();
        let id = match target {
            AudioTarget::Output => defaults.sink,
            AudioTarget::Input => defaults.source,
        };
        id.and_then(|id| core.model.audio_node(&id))
            .map(NodeRow::of)
            .ok_or(NoAudio)
    }

    /// The `volume` action (contract §1.4): the default sink's (or source's) volume moved or set
    /// by percentage points, up to `[panel.mixer] max_volume`, through the latest-wins control
    /// (a held key's repeats coalesce); it unmutes, as the mixer's sliders do.
    pub(crate) fn panel_volume_action(&mut self, change: VolumeChange, target: AudioTarget) -> Result<(), NoAudio> {
        let node = self.panel_default_node(target)?;
        let max = self.panel.config.mixer.max_volume.max(1) as f32 / 100.0;
        let current = match self.panel.core.control_shown(ControlKey::Volume(node.id)) {
            Some(ControlValue::Volume(volume)) => volume,
            _ => node.volume,
        };
        let volume = changed_volume(current, change, max);
        self.panel_apply_intents(set_volume(&node, volume, true), None);
        Ok(())
    }

    /// The `toggle-mute` action: the default sink (or source) muted or unmuted.
    pub(crate) fn panel_mute_action(&mut self, target: AudioTarget) -> Result<(), NoAudio> {
        let node = self.panel_default_node(target)?;
        self.panel_apply_intents(vec![toggle_mute(&node)], None);
        Ok(())
    }
}

// ---- the preview's hooks ------------------------------------------------------------------

/// The Mixer (`false`) or Devices (`true`) tab's widget.
pub(crate) fn tab_widget(devices: bool) -> WidgetId {
    tab_id(TABS, usize::from(devices))
}

/// The widgets of node `id`'s mute toggle, percentage and slider.
pub(crate) fn node_widgets(id: NodeId) -> [WidgetId; 3] {
    [part_of(MUTE, id.0), part_of(LABELS, id.0), part_of(SLIDERS, id.0)]
}

#[cfg(test)]
mod tests {
    use skarn_ipc::{action::Action, ErrorCode};
    use skarn_panel_proto::{
        common::Unavailable,
        panel::{Answer, AudioNode, Object},
    };

    use super::*;
    use crate::{
        input::seat_tests::Watchdog,
        ipc::actions::{ActionContext, ActionStart},
        panel::{
            config::PanelConfig,
            fixtures::{
                self, BUILT_IN, FIREFOX_STREAM, HDMI, HDMI_CARD, HEADSET, HEADSET_CARD, MICROPHONE, MUSIC_STREAM,
                SPEAKERS,
            },
            testkit::PanelHarness,
            theme::PanelTheme,
        },
    };

    fn world() -> World {
        let mut world = World::new(PanelTheme::default(), PanelConfig::default());
        world.desk = fixtures::desk();
        world
    }

    fn view() -> AudioView {
        AudioView::of(&fixtures::model())
    }

    fn row(view: &AudioView, id: NodeId) -> NodeRow {
        view.node(id).cloned().unwrap_or_else(|| panic!("{id:?} is shown"))
    }

    #[test]
    fn glyph_thresholds() {
        assert_eq!(volume_glyph(0.0, false), VOLUME_LOW);
        assert_eq!(volume_glyph(0.49, false), VOLUME_LOW);
        // What rounds to 50 % shows as 50 %: the glyph and the label agree.
        assert_eq!(volume_glyph(0.495, false), VOLUME_HIGH);
        assert_eq!(volume_glyph(0.5, false), VOLUME_HIGH);
        assert_eq!(volume_glyph(1.5, false), VOLUME_HIGH);
        for volume in [0.0, 0.3, 0.9] {
            assert_eq!(volume_glyph(volume, true), VOLUME_OFF);
        }
        assert_eq!(percent(0.455), 46);
        assert_eq!(percent(f32::NAN), 0);
        assert_eq!(percent(-1.0), 0);
    }

    #[test]
    fn off_profile_hides_nodes_in_mixer_model() {
        let view = view();
        let ids = |nodes: &[NodeRow]| nodes.iter().map(|node| node.id).collect::<Vec<_>>();
        // The headset's card is off: its sink is not offered, though the helper still lists it.
        assert_eq!(ids(&view.sinks), [SPEAKERS, HDMI]);
        assert_eq!(ids(&view.sources), [MICROPHONE]);
        assert_eq!(view.default_of(true).map(|node| node.id), Some(SPEAKERS));
        let headset = view.devices.iter().find(|device| device.id == HEADSET_CARD).unwrap();
        assert!(headset.off);
        assert_eq!(headset.active, Some(1));
        assert_eq!(
            headset.profiles,
            [(1, "Analog Stereo Output".to_owned()), (0, "Off".to_owned())]
        );
        let built_in = view.devices.iter().find(|device| device.id == BUILT_IN).unwrap();
        assert!(!built_in.off);
        assert_eq!(built_in.profiles.last().map(|(_, label)| label.as_str()), Some("Off"));

        // Switched back on: the sink is there again.
        let mut model = fixtures::model();
        let mut objects = fixtures::audio();
        for object in &mut objects {
            if let skarn_panel_proto::panel::Object::AudioDevice(device) = object {
                if device.id == HEADSET_CARD {
                    device.active = 1;
                }
            }
        }
        model
            .stage(crate::panel::core::model::Staged::Snapshot(Domain::Audio))
            .unwrap();
        for object in objects {
            model.stage(crate::panel::core::model::Staged::Upsert(object)).unwrap();
        }
        model.apply_done().unwrap();
        let view = AudioView::of(&model);
        assert_eq!(ids(&view.sinks), [SPEAKERS, HDMI, HEADSET]);
    }

    #[test]
    fn a_stream_shows_its_app_its_device_and_its_windows_icon() {
        let view = view();
        let desk = fixtures::desk();
        let firefox = row(&view, FIREFOX_STREAM);
        assert_eq!(firefox.title, "Firefox");
        assert_eq!(firefox.target.as_deref(), Some("Built-in Audio Analog Stereo"));
        // Its pid is Firefox's first window's: that window's icon.
        assert_eq!(stream_icon(&firefox, &desk).app_id, "firefox");
        // Its own icon name wins; linked nowhere, it names the default output.
        let music = row(&view, MUSIC_STREAM);
        assert_eq!(
            stream_icon(&music, &desk).name.as_deref(),
            Some("multimedia-audio-player")
        );
        assert_eq!(music.target.as_deref(), Some("Built-in Audio Analog Stereo"));
        // Nothing matches: the generic icon.
        let recorder = row(&view, fixtures::RECORDER_STREAM);
        assert_eq!(recorder.target.as_deref(), Some("Built-in Audio Microphone"));
        assert_eq!(stream_icon(&recorder, &desk).name.as_deref(), Some(STREAM_ICON));
        // By the binary's name when no pid matches.
        let konsole = NodeRow {
            app: Some(StreamApp {
                name: "konsole".into(),
                binary: Some("org.kde.konsole".into()),
                pids: vec![1],
                app_id: None,
                media_name: None,
            }),
            ..recorder
        };
        assert_eq!(stream_icon(&konsole, &desk).app_id, "org.kde.konsole");
    }

    #[test]
    fn volume_changes_stay_between_silence_and_the_top() {
        assert_eq!(changed_volume(0.45, VolumeChange::Raise(5), 1.0), 0.5);
        assert_eq!(changed_volume(0.98, VolumeChange::Raise(5), 1.0), 1.0);
        assert_eq!(changed_volume(0.02, VolumeChange::Lower(5), 1.0), 0.0);
        assert_eq!(changed_volume(0.45, VolumeChange::Set(80), 1.0), 0.8);
        assert_eq!(changed_volume(0.45, VolumeChange::Set(100), 1.0), 1.0);
        assert_eq!(changed_volume(1.0, VolumeChange::Raise(5), 1.5), 1.05);
        // Set above the top elsewhere: raising leaves it, lowering counts down from the top (the
        // scale the sliders show), so a step down never lands on a value they cannot draw.
        assert_eq!(changed_volume(1.3, VolumeChange::Raise(5), 1.0), 1.3);
        assert_eq!(changed_volume(1.3, VolumeChange::Lower(5), 1.0), 0.95);
        assert_eq!(changed_volume(1.3, VolumeChange::Lower(5), 1.5), 1.25);
        assert_eq!(changed_volume(f32::NAN, VolumeChange::Raise(5), 1.0), 0.05);
    }

    #[test]
    fn the_button_shows_the_default_output_and_acts_on_it() {
        let mut world = world();
        world.changed = DomainSet::AUDIO;
        let mut mixer = Mixer::default();
        assert!(mixer.model_changed(&fixtures::model(), &world));
        let cx = world.cx(fixtures::OUTPUT, None);
        assert_eq!(
            mixer.tooltip(&cx, MIXER).as_deref(),
            Some("Volume 45% · Built-in Audio Analog Stereo")
        );
        let anchor = &mixer.bar_anchors(&cx)[0];
        assert_eq!(anchor.label.as_deref(), Some("45%"));

        // A notch up: 50 %, set and let go at once; a middle click mutes.
        let up = PanelActivation::Wheel {
            dx: 0.0,
            dy: -15.0,
            v120: Some(-120),
        };
        assert_eq!(
            mixer.activate(&cx, MIXER, up),
            [
                Intent::SetControl {
                    key: ControlKey::Volume(SPEAKERS),
                    value: ControlValue::Volume(0.5)
                },
                Intent::ReleaseControl(ControlKey::Volume(SPEAKERS))
            ]
        );
        let middle = PanelActivation::Click {
            button: MouseButton::Middle,
            double: false,
        };
        assert_eq!(
            mixer.activate(&cx, MIXER, middle),
            [Intent::Helper {
                body: Req::SetMute {
                    node: SPEAKERS,
                    mute: true
                },
                target: ReplyTarget::None
            }]
        );

        // While its control is held the button shows the control's value, not the model's.
        world
            .controls
            .insert(ControlKey::Volume(SPEAKERS), ControlValue::Volume(0.62));
        let cx = world.cx(fixtures::OUTPUT, None);
        assert_eq!(mixer.bar_anchors(&cx)[0].label.as_deref(), Some("62%"));

        // Without PipeWire: the struck-out glyph, no percentage, nothing to act on.
        world.services.insert(
            Service::Audio,
            ServiceState::Unavailable {
                reason: Unavailable::NoPipeWire,
                detail: String::new(),
            },
        );
        let cx = world.cx(fixtures::OUTPUT, None);
        let anchor = &mixer.bar_anchors(&cx)[0];
        assert!(anchor.state.disabled && anchor.label.as_deref() == Some(""));
        assert_eq!(mixer.tooltip(&cx, MIXER).as_deref(), Some("Audio unavailable"));
        assert!(mixer.activate(&cx, MIXER, up).is_empty());
        assert!(mixer.activate(&cx, MIXER, middle).is_empty());
    }

    #[test]
    fn a_dropdown_choice_names_what_the_popup_offered() {
        let mut mixer = Mixer::default();
        let world = World {
            changed: DomainSet::AUDIO,
            ..world()
        };
        mixer.model_changed(&fixtures::model(), &world);
        let cx = world.cx(fixtures::OUTPUT, None);
        let popup = MixerPopup::new(mixer.view.clone(), mixer.dropdown.clone());
        let Some(Intent::Dropdown { owner, model, .. }) = popup.open_dropdown(Part::Defaults { output: true }, SINKS)
        else {
            panic!("the outputs' dropdown opens");
        };
        assert_eq!(owner, PopupId::Mixer);
        let labels: Vec<&str> = model.items.iter().map(|item| item.label.as_str()).collect();
        assert_eq!(labels, ["Built-in Audio Analog Stereo", "HDMI / DisplayPort"]);
        assert_eq!(
            mixer.menu_outcome(&PopupId::Mixer, MenuOutcome::Activated(vec![1]), &cx),
            [Intent::Helper {
                body: Req::SetDefault { node: HDMI },
                target: ReplyTarget::None
            }]
        );
        // Taken: a second outcome finds nothing offered.
        assert!(mixer
            .menu_outcome(&PopupId::Mixer, MenuOutcome::Activated(vec![0]), &cx)
            .is_empty());

        // The headset's profiles: Analog Stereo Output (index 1), then Off.
        popup.open_dropdown(Part::Profile(HEADSET_CARD), PROFILES).unwrap();
        assert!(mixer.menu_outcome(&PopupId::Mixer, MenuOutcome::Closed, &cx).is_empty());
        popup.open_dropdown(Part::Profile(HEADSET_CARD), PROFILES).unwrap();
        assert_eq!(
            mixer.menu_outcome(&PopupId::Mixer, MenuOutcome::Activated(vec![0]), &cx),
            [Intent::Helper {
                body: Req::SetProfile {
                    device: HEADSET_CARD,
                    index: 1
                },
                target: ReplyTarget::None
            }]
        );
    }

    // ---- the whole compositor ----

    /// The fixture's audio, as the helper publishes it.
    fn send_audio(h: &mut PanelHarness) {
        h.helper.snapshot(Domain::Audio, fixtures::audio());
        h.helper.done();
        h.turn_until("the audio domain", |state| {
            state.panel.core.model.audio_defaults().is_some()
        });
        h.turn();
    }

    fn run(h: &mut PanelHarness, action: &str) -> Result<skarn_ipc::ActionReply, skarn_ipc::ErrorBody> {
        run_action(h, action.parse().unwrap())
    }

    fn run_action(h: &mut PanelHarness, action: Action) -> Result<skarn_ipc::ActionReply, skarn_ipc::ErrorBody> {
        match h.state.run_action(&action, &ActionContext::bind()) {
            ActionStart::Done(result) => result,
            ActionStart::Pending(_) => panic!("{action} answers at once"),
        }
    }

    fn set_volume_of(body: &Req) -> (NodeId, f32) {
        match body {
            Req::SetVolume { node, volume } => (*node, *volume),
            other => panic!("a volume, not {other:?}"),
        }
    }

    #[test]
    fn the_volume_keys_move_the_default_output_one_request_at_a_time() {
        let Some(mut h) = PanelHarness::new() else {
            return;
        };
        let _watchdog = Watchdog::new("the volume actions");
        // Nothing published yet: no default output to change (PN-53's answer).
        let err = run(&mut h, r#"{"volume":"+5"}"#).unwrap_err();
        assert_eq!(err.code, ErrorCode::Unsupported);
        assert_eq!(err.data, Some(serde_json::json!({ "feature": "audio" })));

        send_audio(&mut h);
        assert_eq!(h.anchor("mixer").1.label.as_deref(), Some("45%"));
        run(&mut h, r#"{"volume":"+5"}"#).unwrap();
        let (req, body) = h.helper_request();
        assert_eq!(set_volume_of(&body), (SPEAKERS, 0.5));
        // Two more presses while it is in flight: they coalesce into the latest value, counted
        // from what the control shows, and the bar shows it at once.
        run(&mut h, r#"{"volume":"+5"}"#).unwrap();
        run(&mut h, r#"{"volume":"+5"}"#).unwrap();
        h.turn();
        assert_eq!(h.anchor("mixer").1.label.as_deref(), Some("60%"));
        h.helper.nothing_for(Duration::from_millis(50));
        h.helper.reply(req, Ok(Answer::Ok));
        let (_, body) = h.helper_request();
        let (node, volume) = set_volume_of(&body);
        assert_eq!(node, SPEAKERS);
        assert!((volume - 0.6).abs() < 1e-6, "{volume}");

        run(&mut h, "toggle-mute").unwrap();
        assert_eq!(
            h.helper_request().1,
            Req::SetMute {
                node: SPEAKERS,
                mute: true
            }
        );
        run(&mut h, r#"{"toggle-mute":"input"}"#).unwrap();
        assert_eq!(
            h.helper_request().1,
            Req::SetMute {
                node: MICROPHONE,
                mute: true
            }
        );
        let set = Action::Volume {
            change: VolumeChange::Set(20),
            target: AudioTarget::Input,
        };
        run_action(&mut h, set).unwrap();
        assert_eq!(set_volume_of(&h.helper_request().1), (MICROPHONE, 0.2));

        // PipeWire gone: `unsupported` again.
        h.helper.status(
            Service::Audio,
            ServiceState::Unavailable {
                reason: Unavailable::NoPipeWire,
                detail: String::new(),
            },
        );
        h.helper.done();
        h.turn_until("audio unavailable", |state| {
            state.panel.core.services.get(&Service::Audio) != Some(&ServiceState::Ready)
        });
        let err = run(&mut h, "toggle-mute").unwrap_err();
        assert_eq!(err.data, Some(serde_json::json!({ "feature": "audio" })));
    }

    #[test]
    fn the_popup_mutes_drags_and_chooses_through_the_helper() {
        let Some(mut h) = PanelHarness::new() else {
            return;
        };
        let _watchdog = Watchdog::new("the mixer popup");
        send_audio(&mut h);
        h.click("mixer");
        h.turn();
        let keys: Vec<String> = h.anchors().into_iter().map(|(_, anchor)| anchor.key).collect();
        for key in ["mixer:tab:mixer", "mixer:output:mute", "mixer:stream:51:slider"] {
            assert!(keys.iter().any(|shown| shown == key), "{key} in {keys:?}");
        }
        assert!(!keys.iter().any(|key| key.contains(&HEADSET.0.to_string())));

        // The output's toggle mutes it.
        h.click("mixer:output:mute");
        assert_eq!(
            h.helper_request().1,
            Req::SetMute {
                node: SPEAKERS,
                mute: true
            }
        );

        // Dragging the muted stream's slider from its left part to its middle unmutes it, and
        // its volume follows: the press's value goes out, then (after the reply) the latest.
        let middle = h.anchor_point("mixer:stream:51:slider");
        h.move_to(middle - smithay::utils::Point::from((60.0, 0.0)));
        h.button(MouseButton::Left, true);
        h.move_to(middle);
        h.button(MouseButton::Left, false);
        assert_eq!(
            h.helper_request().1,
            Req::SetMute {
                node: MUSIC_STREAM,
                mute: false
            }
        );
        let (req, body) = h.helper_request();
        let (node, pressed) = set_volume_of(&body);
        assert_eq!(node, MUSIC_STREAM);
        assert!(pressed < 0.5, "the press left of the middle: {pressed}");
        h.helper.reply(req, Ok(Answer::Ok));
        let (node, volume) = set_volume_of(&h.helper_request().1);
        assert_eq!(node, MUSIC_STREAM);
        assert!((volume - 0.5).abs() <= 0.01, "the middle: {volume}");

        // The outputs' dropdown: HDMI becomes the default.
        h.click("mixer:output");
        h.turn();
        h.click("menu:item:1");
        loop {
            if let Req::SetDefault { node } = h.helper_request().1 {
                assert_eq!(node, HDMI);
                break;
            }
        }
    }

    /// The Devices tab: a card's profile dropdown opens, and its choice goes out as `SetProfile`.
    #[test]
    fn the_devices_tab_switches_a_cards_profile() {
        let Some(mut h) = PanelHarness::new() else {
            return;
        };
        let _watchdog = Watchdog::new("the profile dropdown");
        send_audio(&mut h);
        h.click("mixer");
        h.turn();
        h.click("mixer:tab:devices");
        h.turn();
        let key = format!("mixer:device:{}", HEADSET_CARD.0);
        h.click(&key);
        h.turn();
        // Analog Stereo Output is the headset's first profile.
        h.click("menu:item:0");
        loop {
            if let Req::SetProfile { device, index } = h.helper_request().1 {
                assert_eq!((device, index), (HEADSET_CARD, 1));
                break;
            }
        }
    }

    // ---- the volume on the scale every other tool shows (S2.FIX.5) ----

    /// A sink that keeps its volume as PipeWire does, linear (the cube of what the tools show),
    /// and echoes it back on the cubic scale: what the helper publishes for one.
    struct CubicSink {
        linear: f32,
    }

    impl CubicSink {
        fn at(volume: f32) -> CubicSink {
            CubicSink { linear: volume.powi(3) }
        }

        fn write(&mut self, volume: f32) {
            self.linear = volume.powi(3);
        }

        /// The helper's echo of the speakers: the volume as read back.
        fn echo(&self, h: &mut PanelHarness) {
            let Some(Object::AudioNode(node)) = fixtures::audio()
                .into_iter()
                .find(|object| matches!(object, Object::AudioNode(node) if node.id == SPEAKERS))
            else {
                panic!("the fixture has the speakers");
            };
            h.helper.upsert(Object::AudioNode(AudioNode {
                volume: self.linear.cbrt(),
                mute: false,
                ..node
            }));
            h.helper.done();
            h.turn();
        }
    }

    /// Runs `action` and returns the volume the helper is asked to set the speakers to, having
    /// answered it and echoed it from `sink`; the mixer button's label follows.
    fn step(h: &mut PanelHarness, sink: &mut CubicSink, action: &str) -> (f32, String) {
        run(h, action).unwrap();
        let (req, body) = h.helper_request();
        let (node, volume) = set_volume_of(&body);
        assert_eq!(node, SPEAKERS);
        h.helper.reply(req, Ok(Answer::Ok));
        sink.write(volume);
        sink.echo(h);
        // The echo window over: the model's volume shows.
        h.advance(Duration::from_millis(300));
        h.turn();
        (volume, h.anchor("mixer").1.label.unwrap_or_default())
    }

    /// 100 % down to 0 by the volume action, each step echoed by a nonlinear sink: the volume
    /// and the label only fall, by a step each, never rising or leaving 0..=100.
    #[test]
    fn the_volume_action_walks_100_to_0_without_a_jump() {
        let Some(mut h) = PanelHarness::new() else {
            return;
        };
        let _watchdog = Watchdog::new("the volume walk");
        send_audio(&mut h);
        let mut sink = CubicSink::at(1.0);
        sink.echo(&mut h);
        h.advance(Duration::from_millis(300));
        h.turn();
        assert_eq!(h.anchor("mixer").1.label.as_deref(), Some("100%"));
        let mut last = (1.0f32, 100u32);
        for expected in (0..20).rev().map(|n| n * 5) {
            let (volume, label) = step(&mut h, &mut sink, r#"{"volume":"-5"}"#);
            let shown: u32 = label
                .trim_end_matches('%')
                .parse()
                .unwrap_or_else(|_| panic!("{label:?}"));
            assert_eq!(shown, expected, "{label}");
            assert!(volume < last.0 && shown < last.1, "{volume} after {}: {label}", last.0);
            last = (volume, shown);
        }
        // At 0 it stays 0.
        let (volume, label) = step(&mut h, &mut sink, r#"{"volume":"-5"}"#);
        assert_eq!((volume, label.as_str()), (0.0, "0%"));
    }

    /// A sink another tool left at 130 %: the first step down lands on the sliders' scale (95 %),
    /// not at 125 %.
    #[test]
    fn stepping_down_from_above_the_top_lands_on_the_scale() {
        let Some(mut h) = PanelHarness::new() else {
            return;
        };
        let _watchdog = Watchdog::new("the volume from 130");
        send_audio(&mut h);
        let mut sink = CubicSink::at(1.3);
        sink.echo(&mut h);
        h.advance(Duration::from_millis(300));
        h.turn();
        assert_eq!(h.anchor("mixer").1.label.as_deref(), Some("130%"));
        let (volume, label) = step(&mut h, &mut sink, r#"{"volume":"-5"}"#);
        assert!((volume - 0.95).abs() < 1e-6, "{volume}");
        assert_eq!(label, "95%");
    }

    /// The wheel from 100 % down: every notch a step lower, echoed back by a nonlinear sink.
    #[test]
    fn the_wheel_walks_100_to_0_without_a_jump() {
        let world = world();
        let mut row = row(&view(), SPEAKERS);
        row.volume = 1.0;
        let mut sink = CubicSink::at(1.0);
        let mut last = 1.0f32;
        for expected in (0..20).rev().map(|n| n * 5) {
            let intents = wheel(&world, &row, 1.0);
            let Some(Intent::SetControl {
                value: ControlValue::Volume(volume),
                ..
            }) = intents
                .iter()
                .find(|intent| matches!(intent, Intent::SetControl { .. }))
            else {
                panic!("a notch sets the volume: {intents:?}");
            };
            assert_eq!(percent(*volume), expected);
            assert!(*volume < last, "{volume} after {last}");
            last = *volume;
            sink.write(*volume);
            row.volume = sink.linear.cbrt();
        }
        assert!(wheel(&world, &row, 1.0).is_empty(), "nothing below 0");
    }

    /// A drag that takes hold of the knob at 100 % and goes left: the press does not move the
    /// volume, then it only falls.
    #[test]
    fn dragging_from_100_only_goes_down() {
        let Some(mut h) = PanelHarness::new() else {
            return;
        };
        let _watchdog = Watchdog::new("the slider drag from 100");
        send_audio(&mut h);
        let mut sink = CubicSink::at(1.0);
        sink.echo(&mut h);
        h.click("mixer");
        h.turn();
        let (_, anchor) = h.anchor("mixer:output:slider");
        let middle = h.anchor_point("mixer:output:slider");
        let knob_centre = middle.x + f64::from(anchor.rect.size.w) / 2.0 - 7.0;
        // Pressed on the knob's left edge: the volume stays where it is.
        h.move_to((knob_centre - 7.0, middle.y));
        h.button(MouseButton::Left, true);
        let mut sent = Vec::new();
        let mut collect = |h: &mut PanelHarness, sink: &mut CubicSink| {
            let (req, body) = h.helper_request();
            let (_, volume) = set_volume_of(&body);
            sent.push(volume);
            h.helper.reply(req, Ok(Answer::Ok));
            sink.write(volume);
            sink.echo(h);
        };
        collect(&mut h, &mut sink);
        for at in [30.0, 60.0, 120.0, 200.0] {
            h.move_to((knob_centre - at, middle.y));
            collect(&mut h, &mut sink);
        }
        h.button(MouseButton::Left, false);
        assert_eq!(sent[0], 1.0, "the press moved it");
        assert!(sent.iter().all(|volume| *volume <= 1.0), "{sent:?}");
        assert!(sent.windows(2).all(|pair| pair[1] < pair[0]), "{sent:?}");
    }

    // ---- the popup at the user's geometry (S2.FIX.6) ----

    /// A harness with one 2560 x 1440 output at `scale` (the user's 3840 x 2160 panel is 1.5) and
    /// the sliders' top at `max` percent; the popup opens above the volume button, at the right.
    fn user_output(scale: f64, max: u32) -> Option<PanelHarness> {
        use crate::{
            config::Config,
            panel::testkit::{Options, TestOutput, OUT},
        };
        let mut config = Config::without_panel();
        config.panel.mixer.max_volume = max;
        PanelHarness::with(Options {
            outputs: vec![TestOutput::new(OUT, (2560, 1440), scale)],
            config,
            ..Options::default()
        })
    }

    /// The percentage the output's slider shows, as a number.
    fn shown_percent(h: &mut PanelHarness) -> u32 {
        let label = h
            .anchor("mixer:output:slider")
            .1
            .label
            .expect("the slider's percentage");
        label
            .trim_end_matches('%')
            .parse()
            .unwrap_or_else(|_| panic!("{label:?}"))
    }

    /// Answers what the helper was sent so far, echoing each volume from `sink`: the volumes asked for.
    fn drain_volumes(h: &mut PanelHarness, sink: &mut CubicSink) -> Vec<f64> {
        let mut sent = Vec::new();
        while let Some((message, _)) = h.helper.try_next() {
            if let skarn_panel_proto::panel::ToHelper::Request { req, body } = message {
                if let Req::SetVolume { volume, .. } = body {
                    sent.push(f64::from(volume));
                    sink.write(volume);
                }
                h.helper.reply(req, Ok(Answer::Ok));
            }
        }
        sink.echo(h);
        sent
    }

    /// The knob at 64 % is pressed and the pointer goes left: the press does not move the volume,
    /// the value and the percentage follow the pointer one for one, nothing shows more than the
    /// top, and on release the popup shows what the drag ended on, in the echo window and after
    /// it. At every scale, with the sliders' top at 100 % and at 150 %, with the pointer's grab
    /// on the knob's left, middle and right.
    #[test]
    fn a_drag_takes_hold_of_the_knob_follows_the_pointer_and_ends_where_it_was() {
        for scale in [1.0, 1.25, 1.5, 1.75, 2.0, 2.5] {
            for max in [100u32, 150] {
                for grab in [-6.7f64, 0.0, 5.3] {
                    let Some(mut h) = user_output(scale, max) else {
                        return;
                    };
                    let _watchdog = Watchdog::new("the slider drag at the user's geometry");
                    send_audio(&mut h);
                    let mut sink = CubicSink::at(0.64);
                    sink.echo(&mut h);
                    h.advance(Duration::from_millis(300));
                    h.click("mixer");
                    h.turn();
                    let (_, anchor) = h.anchor("mixer:output:slider");
                    let middle = h.anchor_point("mixer:output:slider");
                    let (width, left) = (
                        f64::from(anchor.rect.size.w),
                        middle.x - f64::from(anchor.rect.size.w) / 2.0,
                    );
                    let travel = width - 14.0;
                    let top = f64::from(max) / 100.0;
                    let knob = |volume: f64| left + 7.0 + volume / top * travel;
                    let context = format!("scale {scale}, top {max}, grab {grab}");
                    assert_eq!(shown_percent(&mut h), 64, "{context}");

                    h.move_to((knob(0.64) + grab, middle.y));
                    h.button(MouseButton::Left, true);
                    let mut sent = Vec::new();
                    sent.extend(drain_volumes(&mut h, &mut sink));
                    assert!(
                        sent.len() == 1 && (sent[0] - 0.64).abs() < 1e-6,
                        "the press moved the volume: {sent:?}, {context}"
                    );
                    for at in [0.6f64, 0.5, 0.4, 0.3] {
                        // The knob is where the pointer is, less the offset it took hold at, and
                        // the percentage is the knob's: at once, not at the helper's echo.
                        h.move_to((knob(at) + grab, middle.y));
                        let label = shown_percent(&mut h);
                        assert!(label <= max, "{label}% over the top: {context}");
                        assert_eq!(
                            label,
                            (at * 100.0).round() as u32,
                            "the label follows the pointer: {context}"
                        );
                        sent.extend(drain_volumes(&mut h, &mut sink));
                    }
                    h.button(MouseButton::Left, false);
                    for _ in 0..3 {
                        h.turn();
                        sent.extend(drain_volumes(&mut h, &mut sink));
                    }
                    // What went out is the drag's values, only falling, ending on the last.
                    assert!(
                        sent.windows(2).all(|pair| pair[1] <= pair[0] + 1e-6),
                        "{sent:?}: {context}"
                    );
                    assert!(sent.iter().all(|volume| *volume <= 0.64 + 1e-6), "{sent:?}: {context}");
                    assert!((sent[sent.len() - 1] - 0.3).abs() <= 0.011, "{sent:?}: {context}");
                    let ended = shown_percent(&mut h);
                    assert_eq!(ended, 30, "{context}");
                    // During the echo window and after it, with the sink's own echo.
                    h.advance(Duration::from_millis(100));
                    assert_eq!(shown_percent(&mut h), ended, "the window: {context}");
                    h.advance(Duration::from_millis(300));
                    assert_eq!(shown_percent(&mut h), ended, "after the window: {context}");
                    assert_eq!(
                        h.anchor("mixer").1.label,
                        Some(format!("{ended}%")),
                        "the button: {context}"
                    );
                }
            }
        }
    }

    /// The user's gesture of S2.FIX.7: the knob at 100 % is pressed and dragged down to 11 % one
    /// frame at a time, held for 300 ms, released, and the hand moves on across the popup; then the
    /// panel runs for five seconds. The sink echoes each write back `delay` frames later, `reorder`
    /// swapping neighbouring echoes, as the real helper's does (cubic, read back as the cube root).
    /// After the release nothing may rise again: at most the last dragged value goes out once more,
    /// and the slider, the percentage and the button settle on the value let go at.
    fn drag_hold_release(scale: f64, delay: usize, reorder: bool) {
        let Some(mut h) = user_output(scale, 100) else {
            return;
        };
        let _watchdog = Watchdog::new("the drag, the hold and the release");
        send_audio(&mut h);
        let mut sink = CubicSink::at(1.0);
        sink.echo(&mut h);
        h.advance(Duration::from_millis(300));
        h.click("mixer");
        h.turn();
        let (_, anchor) = h.anchor("mixer:output:slider");
        let middle = h.anchor_point("mixer:output:slider");
        let (width, left) = (
            f64::from(anchor.rect.size.w),
            middle.x - f64::from(anchor.rect.size.w) / 2.0,
        );
        let knob = |volume: f64| left + 7.0 + volume * (width - 14.0);
        let context = format!("scale {scale}, echo delay {delay}, reorder {reorder}");
        h.move_to((knob(1.0), middle.y));
        h.button(MouseButton::Left, true);
        let mut sent: Vec<(bool, f32)> = Vec::new();
        let mut echoes: std::collections::VecDeque<(usize, f32)> = std::collections::VecDeque::new();
        let mut tick = 0usize;
        // One frame: what the helper was sent is answered, echoed when due, and time moves on.
        let mut frame = |h: &mut PanelHarness, sink: &mut CubicSink, released: bool| {
            while let Some((message, _)) = h.helper.try_next() {
                if let skarn_panel_proto::panel::ToHelper::Request { req, body } = message {
                    if let Req::SetVolume { volume, .. } = body {
                        sent.push((released, volume));
                        echoes.push_back((tick + delay, volume));
                    }
                    h.helper.reply(req, Ok(Answer::Ok));
                }
            }
            tick += 1;
            while echoes.front().is_some_and(|(due, _)| *due <= tick) {
                let (_, mut volume) = echoes.pop_front().unwrap_or_default();
                if reorder && echoes.front().is_some_and(|(due, _)| *due <= tick) {
                    // The next one first, this one after it.
                    if let Some((_, next)) = echoes.front_mut() {
                        std::mem::swap(&mut volume, next);
                    }
                }
                sink.write(volume);
                sink.echo(h);
            }
            h.advance(Duration::from_millis(17));
        };
        for step in 0..=50 {
            h.move_to((knob(1.0 - 0.89 * f64::from(step) / 50.0), middle.y));
            frame(&mut h, &mut sink, false);
        }
        for _ in 0..18 {
            frame(&mut h, &mut sink, false);
        }
        h.button(MouseButton::Left, false);
        // The hand wanders off to the right, as it does after a release.
        for step in 0..40 {
            h.move_to((knob(0.11) + f64::from(step) * 12.0, middle.y));
            frame(&mut h, &mut sink, true);
        }
        for _ in 0..300 {
            frame(&mut h, &mut sink, true);
        }
        let dragged = sent
            .iter()
            .rev()
            .find(|(after, _)| !after)
            .map_or(1.0, |(_, volume)| *volume);
        let after: Vec<f32> = sent
            .iter()
            .filter(|(after, _)| *after)
            .map(|(_, volume)| *volume)
            .collect();
        assert!(
            after.len() <= 1 && after.iter().all(|volume| (volume - dragged).abs() < 1e-6),
            "after the release: {after:?}, dragged to {dragged}: {context}"
        );
        let ended = (dragged * 100.0).round() as u32;
        assert!((10..=12).contains(&ended), "{ended}: {context}");
        assert_eq!(shown_percent(&mut h), ended, "the percentage: {context}");
        assert_eq!(
            h.anchor("mixer").1.label,
            Some(format!("{ended}%")),
            "the button: {context}"
        );
    }

    #[test]
    fn a_drag_held_and_released_stays_where_it_was_let_go() {
        for scale in [1.0, 1.5, 2.0] {
            for (delay, reorder) in [(0, false), (1, false), (3, false), (20, false), (3, true)] {
                drag_hold_release(scale, delay, reorder);
            }
        }
    }

    /// The release comes in the same batch of input as the motions before and after it (the
    /// backend drains what libinput has, then draws a frame), with a stream leaving the popup
    /// meanwhile: the drag still ends where the release found it.
    #[test]
    fn a_release_batched_with_motion_ends_the_drag() {
        use smithay::backend::input::ButtonState;

        use crate::input::InputSource;

        for batch in [1usize, 3, 8] {
            let Some(mut h) = user_output(1.5, 100) else {
                return;
            };
            let _watchdog = Watchdog::new("the batched release");
            send_audio(&mut h);
            let mut sink = CubicSink::at(1.0);
            sink.echo(&mut h);
            h.advance(Duration::from_millis(300));
            h.click("mixer");
            h.turn();
            let (_, anchor) = h.anchor("mixer:output:slider");
            let middle = h.anchor_point("mixer:output:slider");
            let (width, left) = (
                f64::from(anchor.rect.size.w),
                middle.x - f64::from(anchor.rect.size.w) / 2.0,
            );
            let knob = |volume: f64| left + 7.0 + volume * (width - 14.0);
            h.move_to((knob(1.0), middle.y));
            h.button(MouseButton::Left, true);
            let mut time = 100u32;
            let mut motion = |h: &mut PanelHarness, x: f64| {
                time += 1;
                h.state
                    .pointer_motion_to((x, middle.y).into(), time, InputSource::Physical);
                time
            };
            let mut sent = Vec::new();
            let drain = |h: &mut PanelHarness, sent: &mut Vec<f32>, sink: &mut CubicSink| {
                while let Some((message, _)) = h.helper.try_next() {
                    if let skarn_panel_proto::panel::ToHelper::Request { req, body } = message {
                        if let Req::SetVolume { volume, .. } = body {
                            sent.push(volume);
                            sink.write(volume);
                            sink.echo(h);
                        }
                        h.helper.reply(req, Ok(Answer::Ok));
                    }
                }
            };
            for frame in 0..40usize {
                if frame == 20 {
                    h.helper
                        .remove(skarn_panel_proto::panel::ObjectRef::AudioNode(MUSIC_STREAM));
                    h.helper.done();
                }
                for k in 0..batch {
                    let done = (frame * batch + k) as f64 / (40 * batch) as f64;
                    motion(&mut h, knob(1.0 - 0.89 * done));
                }
                h.turn();
                h.advance(Duration::from_millis(17));
                drain(&mut h, &mut sent, &mut sink);
            }
            let dragged = sent.len();
            assert!(dragged > 10, "the drag sent {dragged}");
            let last = motion(&mut h, knob(0.11));
            h.state
                .pointer_button(0x110, ButtonState::Released, last + 1, InputSource::Physical);
            for k in 0..30 {
                motion(&mut h, knob(0.11) + 10.0 * f64::from(k));
            }
            for _ in 0..60 {
                h.turn();
                h.advance(Duration::from_millis(17));
                drain(&mut h, &mut sent, &mut sink);
            }
            let after = &sent[dragged..];
            assert!(
                after.len() <= 1 && after.iter().all(|volume| *volume < 0.2),
                "batch {batch}: {after:?}"
            );
            assert!(shown_percent(&mut h) <= 12, "batch {batch}");
        }
    }

    /// The volume action right after a drag steps from the value let go at, in the echo window and
    /// after it; so does a wheel notch, which reads the value the popup shows.
    #[test]
    fn the_action_and_the_wheel_after_a_drag_step_from_where_it_was_let_go() {
        let Some(mut h) = user_output(1.5, 100) else {
            return;
        };
        let _watchdog = Watchdog::new("the action after a drag");
        send_audio(&mut h);
        let mut sink = CubicSink::at(1.0);
        sink.echo(&mut h);
        h.advance(Duration::from_millis(300));
        h.click("mixer");
        h.turn();
        let (_, anchor) = h.anchor("mixer:output:slider");
        let middle = h.anchor_point("mixer:output:slider");
        let (width, left) = (
            f64::from(anchor.rect.size.w),
            middle.x - f64::from(anchor.rect.size.w) / 2.0,
        );
        let knob = |volume: f64| left + 7.0 + volume * (width - 14.0);
        h.move_to((knob(1.0), middle.y));
        h.button(MouseButton::Left, true);
        drain_volumes(&mut h, &mut sink);
        h.move_to((knob(0.5), middle.y));
        let last = drain_volumes(&mut h, &mut sink).last().copied();
        assert_eq!(last.map(|volume| (volume * 100.0).round()), Some(50.0));
        h.button(MouseButton::Left, false);
        // In the echo window the action steps from 50, not from what the model said before.
        run(&mut h, r#"{"volume":"-5"}"#).unwrap();
        h.turn();
        let sent: Vec<f64> = drain_volumes(&mut h, &mut sink)
            .iter()
            .map(|v| (v * 100.0).round())
            .collect();
        assert_eq!(sent, [45.0]);
        h.advance(Duration::from_millis(400));
        assert_eq!(shown_percent(&mut h), 45);
        run(&mut h, r#"{"volume":"-5"}"#).unwrap();
        h.turn();
        let sent: Vec<f64> = drain_volumes(&mut h, &mut sink)
            .iter()
            .map(|v| (v * 100.0).round())
            .collect();
        assert_eq!(sent, [40.0]);

        // A wheel notch reads what the popup shows: the held control's value, else the model's.
        let mut world = world();
        let mut speakers = row(&view(), SPEAKERS);
        speakers.volume = 1.0;
        world
            .controls
            .insert(ControlKey::Volume(SPEAKERS), ControlValue::Volume(0.4));
        let down = wheel(&world, &speakers, 1.0);
        assert!(
            matches!(
                down.as_slice(),
                [Intent::SetControl { value: ControlValue::Volume(volume), .. }, Intent::ReleaseControl(_)]
                    if (*volume - 0.35).abs() < 1e-6
            ),
            "{down:?}"
        );
    }

    /// A motion that no press began sets nothing, and an end that arrives while the audio is
    /// stale still lets go of the control (the popup was left dragging, the control held).
    #[test]
    fn only_a_press_starts_a_drag_and_an_end_always_lets_go() {
        let mut mixer = Mixer::default();
        let world = World {
            changed: DomainSet::AUDIO,
            ..world()
        };
        mixer.model_changed(&fixtures::model(), &world);
        let cx = world.cx(fixtures::OUTPUT, None);
        let mut popup = MixerPopup::new(mixer.view.clone(), mixer.dropdown.clone());
        let slider = part_of(SLIDERS, SPEAKERS.0);
        popup.parts.borrow_mut().insert(slider, Part::Slider(SPEAKERS, 200));
        let start = PanelActivation::DragStart { x: 100.0, y: 10.0 };
        let motion = PanelActivation::DragMove { x: 150.0, y: 10.0 };
        let sets = |intents: &[Intent]| intents.iter().any(|intent| matches!(intent, Intent::SetControl { .. }));

        assert!(popup.activate(&cx, slider, motion).is_empty(), "no press, no drag");
        assert!(sets(&popup.activate(&cx, slider, start)));
        assert!(sets(&popup.activate(&cx, slider, motion)));
        let end = popup.activate(&cx, slider, PanelActivation::DragEnd);
        assert_eq!(end, [Intent::ReleaseControl(ControlKey::Volume(SPEAKERS))]);
        assert!(popup.activate(&cx, slider, motion).is_empty(), "after the end, no drag");

        // The audio goes stale mid-drag: the end still releases the control.
        assert!(sets(&popup.activate(&cx, slider, start)));
        Arc::make_mut(&mut popup.view).stale = true;
        assert!(popup.activate(&cx, slider, motion).is_empty());
        assert_eq!(
            popup.activate(&cx, slider, PanelActivation::DragEnd),
            [Intent::ReleaseControl(ControlKey::Volume(SPEAKERS))]
        );
        assert_eq!(popup.dragging, None);
    }

    /// The Devices tab as a click on a card's profile shows it: the dropdown lists what can be
    /// chosen (an unplugged output is not), the choice goes out, and the card row, its dropdown
    /// and the Mixer tab follow PipeWire's `Profile`: Off takes the card's sink out of the Mixer
    /// tab and the profile back puts it there.
    #[test]
    fn a_profile_click_shows_in_the_card_row_the_dropdown_and_the_mixer_tab() {
        use skarn_panel_proto::panel::{AudioDevice, Availability, Profile};

        let Some(mut h) = user_output(1.5, 100) else {
            return;
        };
        let _watchdog = Watchdog::new("the profile click");
        let profile = |index, name: &str, description: &str, priority, available| Profile {
            index,
            name: name.into(),
            description: description.into(),
            priority,
            available,
        };
        let card = |active| AudioDevice {
            id: HDMI_CARD,
            name: "alsa_card.pci-0000_01_00.1".into(),
            description: "GB202 High Definition Audio Controller".into(),
            icon_name: Some("audio-card-analog-pci".into()),
            profiles: vec![
                profile(
                    1,
                    "output:hdmi-stereo",
                    "Digital Stereo (HDMI) Output",
                    5900,
                    Availability::Yes,
                ),
                profile(
                    2,
                    "output:hdmi-stereo-extra1",
                    "Digital Stereo (HDMI 2) Output",
                    5700,
                    Availability::No,
                ),
                profile(11, "pro-audio", "Pro Audio", 1, Availability::Unknown),
                profile(0, "off", "Off", 0, Availability::Yes),
            ],
            active,
        };
        let mut objects: Vec<Object> = fixtures::audio()
            .into_iter()
            .filter(|object| !matches!(object, Object::AudioDevice(other) if other.id == HDMI_CARD))
            .collect();
        objects.push(Object::AudioDevice(card(0)));
        h.helper.snapshot(Domain::Audio, objects);
        h.helper.done();
        h.turn_until("the audio domain", |state| {
            state.panel.core.model.audio_defaults().is_some()
        });
        h.turn();

        let key = format!("mixer:device:{}", HDMI_CARD.0);
        let label = |h: &mut PanelHarness| h.anchor(&key).1.label.expect("the card's label");
        let items = |h: &mut PanelHarness| -> Vec<String> {
            h.anchors()
                .into_iter()
                .filter(|(_, anchor)| anchor.key.starts_with("menu:item:"))
                .filter_map(|(_, anchor)| anchor.label)
                .collect()
        };
        // Echoes what PipeWire does after a `SetProfile`: the card's `Profile` comes back.
        let switch = |h: &mut PanelHarness, index: u32| {
            let (req, body) = h.helper_request();
            assert_eq!(
                body,
                Req::SetProfile {
                    device: HDMI_CARD,
                    index
                }
            );
            h.helper.reply(req, Ok(Answer::Ok));
            h.helper.upsert(Object::AudioDevice(card(index)));
            h.helper.done();
            h.turn();
        };
        let sinks = |h: &mut PanelHarness| {
            h.click("mixer:tab:mixer");
            h.turn();
            h.click("mixer:output");
            h.turn();
            let sinks = items(h);
            h.key("Escape");
            h.turn();
            sinks
        };

        h.click("mixer");
        h.turn();
        assert_eq!(
            sinks(&mut h).len(),
            1,
            "Off: only the speakers' sink is on the Mixer tab"
        );
        h.click("mixer:tab:devices");
        h.turn();
        assert_eq!(label(&mut h), "GB202 High Definition Audio Controller · Off");
        assert!(h.anchor(&key).1.state.disabled, "Off shows dimmed");

        // Its dropdown: what can be chosen by priority, Off last, the unplugged output left out.
        h.click(&key);
        h.turn();
        assert_eq!(items(&mut h), ["Digital Stereo (HDMI) Output", "Pro Audio", "Off"]);
        h.click("menu:item:0");
        switch(&mut h, 1);
        assert_eq!(
            label(&mut h),
            "GB202 High Definition Audio Controller · Digital Stereo (HDMI) Output"
        );
        assert!(!h.anchor(&key).1.state.disabled);
        assert_eq!(sinks(&mut h).len(), 2, "its sink is back on the Mixer tab");

        h.click("mixer:tab:devices");
        h.turn();
        h.click(&key);
        h.turn();
        h.click("menu:item:1");
        switch(&mut h, 11);
        assert_eq!(label(&mut h), "GB202 High Definition Audio Controller · Pro Audio");
        h.click(&key);
        h.turn();
        h.click("menu:item:2");
        switch(&mut h, 0);
        assert_eq!(label(&mut h), "GB202 High Definition Audio Controller · Off");
        assert_eq!(sinks(&mut h).len(), 1, "Off again");
    }
}
