//! The hover preview of an opened app (03 §6.4.3, C15; UX §3): a card above the app's cell with
//! a live picture of each of its windows, a volume row for each stream it is playing, and a row
//! for each media player it owns.
//!
//! # When it shows
//!
//! It opens 300 ms after the pointer came onto a cell ([`PREVIEW_DELAY`], the cell's hit's hover
//! delay), and only while no other popup is open; while one shows, the cells' delay is nothing, so
//! moving along the bar switches it at once. It closes once the pointer has been off both the
//! cell and the card for 250 ms ([`PREVIEW_GRACE`], the hits' leave grace: coming back within it
//! is as if the pointer never left), when the task menu opens, and when another popup takes the
//! slot (C10). It never takes the keyboard. The host tells the cell and the card apart, so the
//! two share what the pointer is on ([`PreviewHover`]): whichever hears the pointer leave last
//! closes the preview.
//!
//! # What it shows
//!
//! A card 360 wide. For each window, in the order a click on the cell cycles through them, a
//! block: a 24 px header (the window's 16 px icon, its title, bold for the active window, and
//! `WS 3` or `WS 3 · minimised` on the right), then its picture, aspect-fitted into at most
//! 336 × 260 when the app has one window and 336 × 160 when it has several; "No preview" shows
//! until the first picture is drawn. A click on a block focuses that window (restoring it when
//! minimised) and closes the preview; a middle click closes the window.
//!
//! Under the windows, each playback stream of the app that is running (03 §6.4.5's matching,
//! [`super::matching`]): its mute button, a slider (dragged or wheeled a step, the core's
//! latest-wins control, A2) and its level; dragging unmutes it. Then each player of the app: its
//! art (a music glyph without), title and artist, a 3 px line at its position (extrapolated from
//! the helper's sample while it plays, redrawn each second), and back, play or pause, and forward,
//! dimmed where the player cannot.
//!
//! # Pictures
//!
//! The pictures are Skarn's own window thumbnails ([`CaptureState::thumbnail_create`]): each
//! window drawn from its own scene, so a window under others, on a hidden workspace or minimised
//! shows whole, at up to 30 frames a second ([`MAX_THUMBNAIL_FPS`], C15), never from a client.
//! [`Skarn::panel_task_preview_sync`] keeps one per block while the preview shows, made at the
//! block's size in the output's pixels, and drops them all when it closes; the capture pass
//! repaints the output when one was drawn ([`Skarn::panel_task_preview_repaint`]).
//!
//! [`CaptureState::thumbnail_create`]: crate::capture::CaptureState::thumbnail_create
//! [`MAX_THUMBNAIL_FPS`]: crate::capture::views::MAX_THUMBNAIL_FPS

use std::{cell::RefCell, collections::BTreeSet, rc::Rc, time::Duration};

use skarn_panel_proto::panel::{AudioNode, Domain, MprisCmd, NodeId, NodeKind, Playback, Player, PlayerCaps, Req};
use smithay::{
    input::pointer::CursorIcon,
    utils::{Logical, Size},
};

use super::{
    groups,
    matching::{player_owner, stream_owner, AppFacts},
    menu::{self, TaskApp},
    TaskGroup,
};
use crate::{
    capture::{views::MAX_THUMBNAIL_FPS, CaptureSource, CaptureState},
    decor::{buttons::Glyph, IconSource},
    panel::{
        component::{Cx, Intent, PanelActivation, PanelPopup, PopupId, World},
        core::{
            images,
            model::PanelModel,
            requests::{ControlKey, ControlValue},
            ReplyTarget,
        },
        desk::{DeskView, TaskWindow},
        host::{AnchorSpec, AnchorState, KeyboardMode, MouseButton, Veil, WallWants},
        strings,
        theme::{PanelText, PanelTheme},
    },
    state::Skarn,
    ui::{
        kit::{
            faded,
            layout::LayoutCx,
            measure::TextMeasure,
            paint::ThumbImage,
            rect, widget_id,
            widgets::{
                progress::progress,
                row::{panel_button, ButtonContent, Label, PanelButton},
                scroll_view,
                slider::{slider, slider_value, slider_wheel, SliderSpec},
                Ctx,
            },
            Align, Fit, Font, FontFamily, Frame, HitOpts, ImageStyle, Rect, ThumbKey, WidgetId,
        },
        thumbs::{self, ThumbSet},
    },
};

/// How long the pointer rests on a cell before its preview opens.
pub const PREVIEW_DELAY: Duration = Duration::from_millis(300);
/// How long the pointer may be off the cell and the card before the preview closes.
pub const PREVIEW_GRACE: Duration = Duration::from_millis(250);

/// The card's width, the room around its content and its content's width.
pub const CARD_WIDTH: i32 = 360;
const PADDING: i32 = 12;
const CONTENT: i32 = CARD_WIDTH - 2 * PADDING;
/// A window block: its header, the header's icon, the gap above the picture, the gap between
/// blocks, and how far its highlight reaches past its content.
const HEADER: i32 = 24;
const HEADER_ICON: i32 = 16;
const PICTURE_GAP: i32 = 4;
const BLOCK_GAP: i32 = 8;
const BLOCK_REACH: i32 = 4;
/// The largest picture: of an app's one window, and of each of several.
const ONE_PICTURE: (i32, i32) = (CONTENT, 260);
const MANY_PICTURES: (i32, i32) = (CONTENT, 160);
const PICTURE_RADIUS: f32 = 4.0;
/// An audio row: its height, the mute button's square, its glyph, the level's width, the
/// slider's track and knob.
const AUDIO_ROW: i32 = 32;
const MUTE: i32 = 28;
const MUTE_GLYPH: f32 = 18.0;
const LEVEL_WIDTH: i32 = 44;
/// A player row: its height, the art, the art's corners, a control button, the progress line.
const PLAYER_ROW: i32 = 64;
const ART: i32 = 48;
const ART_RADIUS: f32 = 4.0;
const MEDIA_BUTTON: i32 = 34;
const PROGRESS: i32 = 3;
/// Between the windows, the streams and the players: a gap, a 1 px divider, a gap.
const SECTION_GAP: i32 = 8;

/// The glyphs (Nerd Font): the volume, muted, a music note, back, play, pause, forward.
const VOLUME_GLYPH: &str = "\u{f057e}";
const MUTED_GLYPH: &str = "\u{f075f}";
const MUSIC_GLYPH: &str = "\u{f075a}";
const PREVIOUS_GLYPH: &str = "\u{f04ae}";
const PLAY_GLYPH: &str = "\u{f040a}";
const PAUSE_GLYPH: &str = "\u{f03e4}";
const NEXT_GLYPH: &str = "\u{f04ad}";

/// The card's own widgets: its background (a hit, so the pointer is on the card between its
/// rows) and the list of windows when it scrolls.
const CARD: WidgetId = widget_id("tasks/preview/card");
const WINDOWS: WidgetId = widget_id("tasks/preview/windows");
const DIVIDER: WidgetId = widget_id("tasks/preview/divider");

/// A window block's parts.
const PART_HIGHLIGHT: u8 = 0;
const PART_ICON: u8 = 1;
const PART_TITLE: u8 = 2;
const PART_CAPTION: u8 = 3;
const PART_SLOT: u8 = 4;
const PART_NO_PICTURE: u8 = 5;
const PART_PICTURE: u8 = 6;

/// The widget of window `id`'s block.
pub fn window_widget(id: &str) -> WidgetId {
    widget_id(&format!("tasks/preview/window/{id}"))
}

/// The key of window `id`'s picture.
pub fn thumb_key(id: &str) -> ThumbKey {
    ThumbKey(widget_id(&format!("tasks/preview/thumb/{id}")))
}

fn mute_widget(node: NodeId) -> WidgetId {
    widget_id(&format!("tasks/preview/mute/{}", node.0))
}

fn volume_widget(node: NodeId) -> WidgetId {
    widget_id(&format!("tasks/preview/volume/{}", node.0))
}

fn player_widget(player: &Player, part: &str) -> WidgetId {
    widget_id(&format!("tasks/preview/player/{}/{part}", player.id.0))
}

/// How the pointer's time on a cell is told (see the module documentation): after
/// [`PREVIEW_DELAY`], or at once while a preview shows on the bar; with [`PREVIEW_GRACE`] to leave.
pub fn cell_opts(preview_shown: bool) -> HitOpts {
    HitOpts {
        hover_delay: if preview_shown { Duration::ZERO } else { PREVIEW_DELAY },
        leave_grace: PREVIEW_GRACE,
        tooltip: false,
    }
}

/// How the pointer's time on the card is told: at once, with [`PREVIEW_GRACE`] to leave, so moving
/// between its widgets never leaves it for an instant.
const CARD_OPTS: HitOpts = HitOpts {
    hover_delay: Duration::ZERO,
    leave_grace: PREVIEW_GRACE,
    tooltip: false,
};

/// Where the pointer is, as far as the preview is concerned: the cell it rests on (the key of its
/// group) and the card's widgets it is on (see the module documentation).
#[derive(Debug, Default)]
pub struct PreviewHover {
    pub cell: Option<String>,
    pub card: BTreeSet<WidgetId>,
}

/// The cells' and the preview's shared [`PreviewHover`].
pub type SharedHover = Rc<RefCell<PreviewHover>>;

/// What the preview shows of the helper's model: the playback streams that run and every
/// player, copied when the model changes (the popup lays out through `&self`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Media {
    pub streams: Vec<AudioNode>,
    pub players: Vec<Player>,
}

impl Media {
    /// Whether the model's change is one the preview shows.
    pub fn concerned(world: &World) -> bool {
        world.changed.contains(Domain::Audio.set()) || world.changed.contains(Domain::Players.set())
    }

    /// The model's running playback streams and players.
    pub fn of(model: &PanelModel) -> Media {
        Media {
            streams: model
                .audio_nodes()
                .filter(|node| node.kind == NodeKind::Playback && node.running && node.app.is_some())
                .cloned()
                .collect(),
            players: model.players().cloned().collect(),
        }
    }
}

/// The streams and players of group `key` of `groups` (in the bar's order), `apps` the catalogue
/// the desktop ids come from.
fn owned<'a>(
    media: &'a Media,
    groups: &[TaskGroup],
    apps: &[TaskApp],
    key: &str,
) -> (Vec<&'a AudioNode>, Vec<&'a Player>) {
    let facts: Vec<AppFacts> = groups
        .iter()
        .map(|group| AppFacts::of(group, menu::entry(group, apps).map(|app| app.id.0.as_str())))
        .collect();
    let Some(index) = facts.iter().position(|app| app.key == key) else {
        return (Vec::new(), Vec::new());
    };
    let streams = media
        .streams
        .iter()
        .filter(|node| node.app.as_ref().and_then(|app| stream_owner(&facts, app)) == Some(index))
        .collect();
    let players = media
        .players
        .iter()
        .filter(|player| player_owner(&facts, player) == Some(index))
        .collect();
    (streams, players)
}

/// The size of window `window`'s picture: its shape fitted into `max`.
fn picture_size(window: &TaskWindow, max: (i32, i32)) -> Size<i32, Logical> {
    let (w, h) = (window.geometry.width, window.geometry.height);
    if w <= 0 || h <= 0 {
        return max.into();
    }
    let fit = (f64::from(max.0) / f64::from(w)).min(f64::from(max.1) / f64::from(h));
    let size = |n: i32, limit: i32| ((f64::from(n) * fit).round() as i32).clamp(1, limit);
    (size(w, max.0), size(h, max.1)).into()
}

/// Where a window block is (card-local, before the list scrolls).
#[derive(Clone, Debug, PartialEq)]
struct Block {
    window: TaskWindow,
    /// The block with its highlight's reach.
    rect: Rect,
    header: Rect,
    picture: Rect,
}

/// The windows' blocks of `group` from `y`, and the height they take.
fn blocks(group: &TaskGroup, y: i32) -> (Vec<Block>, i32) {
    let max = if group.windows.len() > 1 {
        MANY_PICTURES
    } else {
        ONE_PICTURE
    };
    let mut at = y;
    let mut blocks = Vec::new();
    for window in &group.windows {
        let size = picture_size(window, max);
        let header = rect(PADDING, at, CONTENT, HEADER);
        let picture = rect(
            PADDING + (CONTENT - size.w) / 2,
            at + HEADER + PICTURE_GAP,
            size.w,
            size.h,
        );
        let bottom = picture.loc.y + picture.size.h;
        blocks.push(Block {
            window: window.clone(),
            rect: rect(
                PADDING - BLOCK_REACH,
                at - BLOCK_REACH,
                CONTENT + 2 * BLOCK_REACH,
                bottom - at + 2 * BLOCK_REACH,
            ),
            header,
            picture,
        });
        at = bottom + BLOCK_GAP + BLOCK_REACH;
    }
    let height = if blocks.is_empty() {
        0
    } else {
        at - BLOCK_GAP - BLOCK_REACH - y
    };
    (blocks, height)
}

/// The pictures of `key`'s preview on `desk`: each window's key, id and picture size (logical),
/// laid out as the card lays them out.
pub fn picture_slots(desk: &DeskView, key: &str) -> Vec<(ThumbKey, String, Size<i32, Logical>)> {
    let Some(group) = groups(desk, &[]).into_iter().find(|group| group.key == key) else {
        return Vec::new();
    };
    blocks(&group, 0)
        .0
        .into_iter()
        .map(|block| (thumb_key(&block.window.id), block.window.id, block.picture.size))
        .collect()
}

/// The caption of a window's header: its workspace, and whether it is minimised.
fn caption(window: &TaskWindow, desk: &DeskView) -> String {
    let workspace = window
        .workspace
        .as_deref()
        .and_then(|id| desk.workspaces.iter().find(|workspace| workspace.id == id))
        .map(|workspace| match workspace.number {
            Some(number) => number.to_string(),
            None => workspace.label.clone(),
        })
        .unwrap_or_default();
    strings::task_preview_caption(&workspace, window.minimized)
}

/// The icon of `window`, as its titlebar draws it.
fn window_icon(window: &TaskWindow, desk: &DeskView) -> IconSource {
    desk.icons.get(&window.id).cloned().unwrap_or_else(|| IconSource {
        name: window.icon.name.clone(),
        app_id: window.app_id.clone(),
        sandbox_app_id: window.sandbox.as_ref().and_then(|sandbox| sandbox.app_id.clone()),
        ..IconSource::default()
    })
}

/// A player's position (µs) at monotonic `now`: extrapolated from its sample while it plays,
/// within its length.
fn position_us(player: &Player, now: Duration) -> i64 {
    let sample = player.position;
    let mut at = sample.position_us;
    if player.status == Playback::Playing {
        let since = (now.as_micros() as i128 - i128::from(sample.sampled_mono_us)).max(0);
        let rate = if sample.rate.is_finite() {
            sample.rate.max(0.0)
        } else {
            1.0
        };
        at = at.saturating_add((since as f64 * rate) as i64);
    }
    match player.track.length_us {
        Some(length) if length > 0 => at.clamp(0, length),
        _ => at.max(0),
    }
}

/// How far along its track `player` is at `now`, 0 to 1 (0 without a length).
pub fn progress_at(player: &Player, now: Duration) -> f32 {
    match player.track.length_us {
        Some(length) if length > 0 => (position_us(player, now) as f64 / length as f64) as f32,
        _ => 0.0,
    }
}

/// A volume on the cubic scale as the slider shows it, whose top is `max` (the mixer's
/// `max_volume`, 1 at 100 %).
fn slider_of(volume: f32, max: f32) -> f32 {
    if max > 0.0 {
        (volume / max).clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// What screen captures must not show of the preview of `group`: the blocks of its windows
/// marked "no screen cast", which is their titles (a capture has no pictures of a preview at
/// all). When every window of the app is marked, the whole card, which takes the app's stream
/// names and its players' titles with it.
pub fn veil_of(group: &TaskGroup) -> Veil {
    let marked: Vec<WidgetId> = group
        .windows
        .iter()
        .filter(|window| window.no_screencast)
        .map(|window| window_widget(&window.id))
        .collect();
    if marked.is_empty() {
        Veil::None
    } else if marked.len() == group.windows.len() {
        Veil::All
    } else {
        Veil::Widgets(marked)
    }
}

/// The hover preview of group `key` (see the module documentation).
pub struct TaskPreview {
    key: String,
    /// The bar's order of the groups when it opened (a stream belongs to the first that matches).
    order: Vec<String>,
    apps: Vec<TaskApp>,
    media: Media,
    hover: SharedHover,
    /// A volume the user is dragging, or dragged last: the slider shows it, not the model's
    /// echo, until the model moves on (03 §6.7.4).
    dragging: Option<(NodeId, f32)>,
    held: Option<(NodeId, f32)>,
    /// Where each slider was at the last layout, for the drag's positions.
    sliders: RefCell<Vec<(NodeId, Rect)>>,
}

impl TaskPreview {
    pub fn new(key: String, order: Vec<String>, apps: Vec<TaskApp>, media: Media, hover: SharedHover) -> TaskPreview {
        TaskPreview {
            key,
            order,
            apps,
            media,
            hover,
            dragging: None,
            held: None,
            sliders: RefCell::new(Vec::new()),
        }
    }

    /// Its group on `desk`, if it still has windows.
    fn group(&self, desk: &DeskView) -> Option<TaskGroup> {
        groups(desk, &self.order)
            .into_iter()
            .find(|group| group.key == self.key)
    }

    /// Its streams and players on `desk`.
    fn owned(&self, desk: &DeskView) -> (Vec<&AudioNode>, Vec<&Player>) {
        owned(&self.media, &groups(desk, &self.order), &self.apps, &self.key)
    }

    /// The volume stream `node` shows: the dragged one while it is dragged or held, else the
    /// model's.
    fn volume(&self, node: &AudioNode) -> f32 {
        match (self.dragging, self.held) {
            (Some((id, value)), _) | (None, Some((id, value))) if id == node.id => value,
            _ => node.volume,
        }
    }

    /// The height of the streams' and the players' sections for `streams` and `players`.
    fn media_height(streams: usize, players: usize) -> i32 {
        let section = |rows: usize, height: i32| {
            if rows == 0 {
                0
            } else {
                2 * SECTION_GAP + 1 + rows as i32 * height
            }
        };
        section(streams, AUDIO_ROW) + section(players, PLAYER_ROW)
    }

    /// The top of the audio rows in a card `height` tall with `streams` and `players`.
    fn media_top(height: i32, streams: usize, players: usize) -> i32 {
        height - PADDING - TaskPreview::media_height(streams, players)
    }

    /// The divider over a section at `y`, and the section's first row's top.
    fn divider(frame: &mut Frame, theme: &PanelTheme, n: u8, y: i32) -> i32 {
        let line = rect(PADDING, y + SECTION_GAP, CONTENT, 1);
        frame.fill((DIVIDER, n), line, theme.divider, [0.0; 4]);
        line.loc.y + 1 + SECTION_GAP
    }

    /// A window's block.
    fn draw_block(
        &self,
        frame: &mut Frame,
        ctx: &Ctx<'_>,
        cx: &Cx<'_>,
        measure: &mut TextMeasure<'_>,
        block: &Block,
        active: bool,
    ) {
        let theme = cx.theme;
        let id = window_widget(&block.window.id);
        let highlight = if ctx.state.hover == Some(id) {
            theme.card_hover
        } else {
            faded(theme.card_hover, 0.0)
        };
        frame.fill((id, PART_HIGHLIGHT), block.rect, highlight, [6.0; 4]);
        let header = block.header;
        let middle = header.loc.y + header.size.h / 2;
        let icon = rect(header.loc.x, middle - HEADER_ICON / 2, HEADER_ICON, HEADER_ICON);
        frame.icon((id, PART_ICON), icon, &window_icon(&block.window, cx.desk));
        let caption = caption(&block.window, cx.desk);
        let caption_font = theme.font(PanelText::Caption);
        let caption_w = measure.width(&caption, caption_font).min(header.size.w / 2);
        let caption_r = rect(
            header.loc.x + header.size.w - caption_w,
            middle - theme.line(PanelText::Caption) / 2,
            caption_w,
            theme.line(PanelText::Caption),
        );
        frame.text(
            (id, PART_CAPTION),
            caption_r,
            &caption,
            caption_font,
            theme.subtext,
            Align::End,
        );
        let title_style = if active { PanelText::Strong } else { PanelText::Body };
        let title_x = icon.loc.x + HEADER_ICON + 6;
        let title_r = rect(
            title_x,
            middle - theme.line(title_style) / 2,
            (caption_r.loc.x - 8 - title_x).max(0),
            theme.line(title_style),
        );
        frame.text(
            (id, PART_TITLE),
            title_r,
            &block.window.title,
            theme.font(title_style),
            theme.text,
            Align::Start,
        );
        // The slot, "No preview" in it, and the picture over both once it is drawn.
        let picture = block.picture;
        frame.fill((id, PART_SLOT), picture, theme.card, [PICTURE_RADIUS; 4]);
        let line = theme.line(PanelText::Caption);
        let below = rect(
            picture.loc.x,
            picture.loc.y + picture.size.h / 2 + 28,
            picture.size.w,
            line,
        );
        if below.loc.y + line <= picture.loc.y + picture.size.h {
            frame.text(
                (id, PART_NO_PICTURE),
                below,
                strings::TASK_NO_PREVIEW,
                caption_font,
                theme.subtext,
                Align::Centre,
            );
        }
        frame.thumb(
            (id, PART_PICTURE),
            picture,
            thumb_key(&block.window.id),
            [PICTURE_RADIUS; 4],
            Glyph::Window,
            theme.subtext,
        );
        frame.hit_with(id, block.rect, CursorIcon::Pointer, CARD_OPTS);
    }

    /// A stream's row at `r`.
    fn draw_stream(&self, frame: &mut Frame, ctx: &Ctx<'_>, cx: &Cx<'_>, node: &AudioNode, r: Rect) {
        let theme = cx.theme;
        let middle = r.loc.y + r.size.h / 2;
        let glyph = Font {
            size: (theme.font_size * MUTE_GLYPH / 13.0).round().max(1.0),
            bold: false,
            family: FontFamily::Glyphs,
        };
        let mute = mute_widget(node.id);
        let (symbol, colour) = if node.mute {
            (MUTED_GLYPH, theme.subtext)
        } else {
            (VOLUME_GLYPH, theme.text)
        };
        panel_button(
            frame,
            ctx,
            mute,
            rect(r.loc.x, middle - MUTE / 2, MUTE, MUTE),
            &ButtonContent::Glyph(Label::new(symbol, glyph).color(colour)),
            &PanelButton {
                highlight: MUTE,
                padding: 0,
                opts: CARD_OPTS,
                ..PanelButton::default()
            },
        );
        let max = cx.config.mixer.max_volume as f32 / 100.0;
        let volume = self.volume(node);
        let track = rect(
            r.loc.x + MUTE + 8,
            r.loc.y,
            (r.size.w - MUTE - 8 - LEVEL_WIDTH - 8).max(1),
            r.size.h,
        );
        let spec = SliderSpec {
            step: cx.config.mixer.step as f32 / 100.0 / max.max(0.01),
            ..SliderSpec::new(slider_of(volume, max))
        };
        slider(frame, ctx, volume_widget(node.id), track, &spec);
        self.sliders.borrow_mut().push((node.id, track));
        let level = strings::task_preview_level(volume);
        let font = theme.font(PanelText::Caption);
        let level_r = rect(
            r.loc.x + r.size.w - LEVEL_WIDTH,
            middle - theme.line(PanelText::Caption) / 2,
            LEVEL_WIDTH,
            theme.line(PanelText::Caption),
        );
        frame.text(
            (volume_widget(node.id), 8),
            level_r,
            &level,
            font,
            theme.subtext,
            Align::End,
        );
    }

    /// A player's row at `r`.
    fn draw_player(&self, frame: &mut Frame, ctx: &Ctx<'_>, cx: &Cx<'_>, player: &Player, r: Rect) {
        let theme = cx.theme;
        let id = player_widget(player, "row");
        let art = rect(r.loc.x, r.loc.y + (r.size.h - ART) / 2, ART, ART);
        match player.track.art {
            Some(image) => frame.image(
                (id, 0),
                art,
                images::key(image),
                ImageStyle {
                    fit: Fit::Cover,
                    radii: [ART_RADIUS; 4],
                    placeholder: Some(theme.card),
                    ..ImageStyle::default()
                },
            ),
            None => {
                frame.fill((id, 0), art, theme.card, [ART_RADIUS; 4]);
                let glyph = theme.font(PanelText::Glyph);
                frame.text((id, 1), art, MUSIC_GLYPH, glyph, theme.subtext, Align::Centre);
            }
        }
        let buttons_w = 3 * MEDIA_BUTTON;
        let text_x = art.loc.x + ART + 8;
        let text_w = (r.loc.x + r.size.w - buttons_w - 8 - text_x).max(0);
        let (strong, caption) = (theme.line(PanelText::Strong), theme.line(PanelText::Caption));
        let top = r.loc.y + (r.size.h - strong - caption - 6 - PROGRESS) / 2;
        let title = if player.track.title.trim().is_empty() {
            player.identity.as_str()
        } else {
            player.track.title.as_str()
        };
        frame.text(
            (id, 2),
            rect(text_x, top, text_w, strong),
            title,
            theme.font(PanelText::Strong),
            theme.text,
            Align::Start,
        );
        let artist = player.track.artists.join(", ");
        frame.text(
            (id, 3),
            rect(text_x, top + strong, text_w, caption),
            &artist,
            theme.font(PanelText::Caption),
            theme.subtext,
            Align::Start,
        );
        progress(
            frame,
            ctx,
            player_widget(player, "progress"),
            rect(text_x, top + strong + caption + 6, text_w.max(1), PROGRESS),
            progress_at(player, cx.now.mono),
            theme.accent,
        );
        let playing = player.status == Playback::Playing;
        let controls = [
            ("previous", PREVIOUS_GLYPH, player.can.contains(PlayerCaps::PREVIOUS)),
            (
                "play",
                if playing { PAUSE_GLYPH } else { PLAY_GLYPH },
                player
                    .can
                    .contains(if playing { PlayerCaps::PAUSE } else { PlayerCaps::PLAY }),
            ),
            ("next", NEXT_GLYPH, player.can.contains(PlayerCaps::NEXT)),
        ];
        let glyph = theme.font(PanelText::Glyph);
        for (n, (part, symbol, enabled)) in controls.into_iter().enumerate() {
            let x = r.loc.x + r.size.w - buttons_w + n as i32 * MEDIA_BUTTON;
            panel_button(
                frame,
                ctx,
                player_widget(player, part),
                rect(x, r.loc.y + (r.size.h - MEDIA_BUTTON) / 2, MEDIA_BUTTON, MEDIA_BUTTON),
                &ButtonContent::Glyph(Label::new(symbol, glyph)),
                &PanelButton {
                    enabled,
                    highlight: MEDIA_BUTTON,
                    padding: 0,
                    opts: CARD_OPTS,
                    ..PanelButton::default()
                },
            );
        }
    }

    /// The pointer came onto `widget` of the card, or left it: the preview closes once it is on
    /// neither the card nor its cell.
    fn hovered(&mut self, widget: WidgetId, how: &PanelActivation) -> Vec<Intent> {
        let mut hover = self.hover.borrow_mut();
        match how {
            PanelActivation::HoverEnter => {
                hover.card.insert(widget);
                Vec::new()
            }
            PanelActivation::HoverLeave => {
                hover.card.remove(&widget);
                if hover.card.is_empty() && hover.cell.as_deref() != Some(self.key.as_str()) {
                    vec![Intent::ClosePopup]
                } else {
                    Vec::new()
                }
            }
            _ => Vec::new(),
        }
    }
}

impl PanelPopup for TaskPreview {
    fn id(&self) -> PopupId {
        PopupId::TaskPreview(self.key.clone())
    }

    fn size(&self, cx: &Cx<'_>, _lcx: &mut LayoutCx<'_, '_>) -> Size<i32, Logical> {
        let Some(group) = self.group(cx.desk) else {
            return (CARD_WIDTH, 2 * PADDING).into();
        };
        let (_, windows) = blocks(&group, PADDING);
        let (streams, players) = self.owned(cx.desk);
        let height = 2 * PADDING + windows + TaskPreview::media_height(streams.len(), players.len());
        (CARD_WIDTH, height).into()
    }

    fn layout(&self, cx: &Cx<'_>, size: Size<i32, Logical>, lcx: &mut LayoutCx<'_, '_>) -> Frame {
        let mut frame = Frame::new(size);
        let theme = lcx.theme;
        let ctx = Ctx {
            theme,
            state: lcx.state,
        };
        // No border: the popup's shadow draws its edge, as the menus'.
        frame.fill((CARD, 0), frame.bounds(), theme.card, [theme.radius as f32; 4]);
        frame.hit_with(CARD, frame.bounds(), CursorIcon::Default, CARD_OPTS);
        self.sliders.borrow_mut().clear();
        let Some(group) = self.group(cx.desk) else {
            return frame;
        };
        let (streams, players) = self.owned(cx.desk);
        let media = TaskPreview::media_height(streams.len(), players.len());
        // The windows get what the streams and players leave; they scroll when it is too little.
        let (_, content) = blocks(&group, 0);
        let room = (size.h - 2 * PADDING - media).max(0);
        let active = cx.desk.active_window.as_deref();
        let viewport = rect(0, PADDING, size.w, room);
        let measure = &mut *lcx.measure;
        let mut draw = |frame: &mut Frame, top: i32| {
            for block in blocks(&group, top).0 {
                let is_active = active == Some(block.window.id.as_str());
                self.draw_block(frame, &ctx, cx, measure, &block, is_active);
            }
        };
        if content > room {
            scroll_view(&mut frame, &ctx, WINDOWS, viewport, content, draw);
        } else {
            draw(&mut frame, PADDING);
        }

        let mut y = TaskPreview::media_top(size.h, streams.len(), players.len());
        if !streams.is_empty() {
            y = TaskPreview::divider(&mut frame, cx.theme, 0, y);
            for node in &streams {
                self.draw_stream(&mut frame, &ctx, cx, node, rect(PADDING, y, CONTENT, AUDIO_ROW));
                y += AUDIO_ROW;
            }
        }
        if !players.is_empty() {
            y = TaskPreview::divider(&mut frame, cx.theme, 1, y);
            for player in &players {
                self.draw_player(&mut frame, &ctx, cx, player, rect(PADDING, y, CONTENT, PLAYER_ROW));
                y += PLAYER_ROW;
            }
        }
        // Every hit of the card counts as being on it, the sliders' drag areas included.
        for hit in &mut frame.hits {
            hit.opts = CARD_OPTS;
        }
        frame
    }

    fn activate(&mut self, cx: &Cx<'_>, widget: WidgetId, how: PanelActivation) -> Vec<Intent> {
        if matches!(how, PanelActivation::HoverEnter | PanelActivation::HoverLeave) {
            return self.hovered(widget, &how);
        }
        let Some(group) = self.group(cx.desk) else {
            return Vec::new();
        };
        // A window's block.
        if let Some(window) = group.windows.iter().find(|window| window_widget(&window.id) == widget) {
            let id = Some(window.id.clone());
            return match how {
                PanelActivation::Click {
                    button: MouseButton::Left,
                    ..
                } => vec![
                    Intent::Action(skarn_ipc::Action::FocusWindow {
                        id,
                        app_id: None,
                        title: None,
                        raise: true,
                        warp_pointer: false,
                    }),
                    Intent::ClosePopup,
                ],
                PanelActivation::Click {
                    button: MouseButton::Middle,
                    ..
                } => vec![Intent::Action(skarn_ipc::Action::CloseWindow { id })],
                _ => Vec::new(),
            };
        }
        let max = cx.config.mixer.max_volume as f32 / 100.0;
        let (streams, players) = self.owned(cx.desk);
        // A stream's mute button or slider.
        if let Some(node) = streams.iter().find(|node| mute_widget(node.id) == widget) {
            return match how {
                PanelActivation::Click {
                    button: MouseButton::Left,
                    ..
                } => vec![Intent::Helper {
                    body: Req::SetMute {
                        node: node.id,
                        mute: !node.mute,
                    },
                    target: ReplyTarget::None,
                }],
                _ => Vec::new(),
            };
        }
        if let Some(node) = streams.iter().find(|node| volume_widget(node.id) == widget) {
            let key = ControlKey::Volume(node.id);
            let track = self
                .sliders
                .borrow()
                .iter()
                .find(|(id, _)| *id == node.id)
                .map(|(_, r)| *r);
            let spec = SliderSpec {
                step: cx.config.mixer.step as f32 / 100.0 / max.max(0.01),
                ..SliderSpec::new(slider_of(self.volume(node), max))
            };
            let (node_id, muted) = (node.id, node.mute);
            let unmute = || Intent::Helper {
                body: Req::SetMute {
                    node: node_id,
                    mute: false,
                },
                target: ReplyTarget::None,
            };
            return match how {
                PanelActivation::DragStart { x, .. } | PanelActivation::DragMove { x, .. } => {
                    let Some(track) = track else {
                        return Vec::new();
                    };
                    let value = slider_value(track, &spec, x) * max;
                    let starting = matches!(how, PanelActivation::DragStart { .. });
                    self.dragging = Some((node_id, value));
                    let mut intents = Vec::new();
                    // Dragging a muted stream unmutes it (03 §6.4.3).
                    if starting && muted {
                        intents.push(unmute());
                    }
                    intents.push(Intent::SetControl {
                        key,
                        value: ControlValue::Volume(value),
                    });
                    intents
                }
                PanelActivation::DragEnd => {
                    self.held = self.dragging.take();
                    vec![Intent::ReleaseControl(key)]
                }
                PanelActivation::Wheel { dy, .. } => {
                    let value = slider_wheel(&spec, spec.value, dy) * max;
                    self.held = Some((node_id, value));
                    vec![
                        Intent::SetControl {
                            key,
                            value: ControlValue::Volume(value),
                        },
                        Intent::ReleaseControl(key),
                    ]
                }
                _ => Vec::new(),
            };
        }
        // A player's controls.
        for player in &players {
            let cmd = if widget == player_widget(player, "previous") {
                MprisCmd::Previous
            } else if widget == player_widget(player, "play") {
                MprisCmd::PlayPause
            } else if widget == player_widget(player, "next") {
                MprisCmd::Next
            } else {
                continue;
            };
            return match how {
                PanelActivation::Click {
                    button: MouseButton::Left,
                    ..
                } => vec![Intent::Helper {
                    body: Req::Mpris {
                        player: player.id,
                        generation: player.generation,
                        cmd,
                    },
                    target: ReplyTarget::None,
                }],
                _ => Vec::new(),
            };
        }
        Vec::new()
    }

    fn keyboard(&self) -> KeyboardMode {
        KeyboardMode::None
    }

    fn model_changed(&mut self, model: &PanelModel, world: &World) -> bool {
        if !Media::concerned(world) {
            return false;
        }
        let media = Media::of(model);
        if media == self.media {
            return false;
        }
        // The model moved on: a volume let go shows the model's again.
        if self.dragging.is_none() {
            self.held = None;
        }
        self.media = media;
        true
    }

    fn wall_changed(&mut self, world: &World) -> bool {
        // A playing player's line moves on (a second at a time: A15).
        self.owned(&world.desk)
            .1
            .iter()
            .any(|player| player.status == Playback::Playing)
    }

    fn wall_wants(&self, cx: &Cx<'_>) -> WallWants {
        let playing = self
            .owned(cx.desk)
            .1
            .iter()
            .any(|player| player.status == Playback::Playing && player.track.length_us.is_some());
        WallWants {
            seconds: playing,
            at_unix_ms: None,
        }
    }

    fn veil(&self, cx: &Cx<'_>) -> Veil {
        self.group(cx.desk).map_or(Veil::None, |group| veil_of(&group))
    }

    fn anchors(&self, cx: &Cx<'_>) -> Vec<AnchorSpec> {
        let mut anchors = vec![AnchorSpec::surface("task-preview").label(self.key.clone())];
        let Some(group) = self.group(cx.desk) else {
            return anchors;
        };
        let active = cx.desk.active_window.as_deref();
        for window in &group.windows {
            anchors.push(
                AnchorSpec::widget(format!("task-preview:window:{}", window.id), window_widget(&window.id))
                    .label(window.title.clone())
                    .state(AnchorState {
                        selected: active == Some(window.id.as_str()),
                        ..AnchorState::default()
                    }),
            );
        }
        let (streams, players) = self.owned(cx.desk);
        for node in streams {
            let id = node.id.0;
            anchors.push(
                AnchorSpec::widget(format!("task-preview:volume:{id}"), volume_widget(node.id))
                    .label(strings::task_preview_level(self.volume(node))),
            );
            anchors.push(
                AnchorSpec::widget(format!("task-preview:mute:{id}"), mute_widget(node.id)).state(AnchorState {
                    selected: node.mute,
                    ..AnchorState::default()
                }),
            );
        }
        for player in players {
            let id = player.id.0;
            anchors.push(
                AnchorSpec::widget(format!("task-preview:player:{id}"), player_widget(player, "play"))
                    .label(player.track.title.clone())
                    .state(AnchorState {
                        selected: player.status == Playback::Playing,
                        disabled: !player.can.intersects(PlayerCaps::PLAY | PlayerCaps::PAUSE),
                        ..AnchorState::default()
                    }),
            );
        }
        anchors
    }

    fn closed(&mut self, _cx: &Cx<'_>) -> Vec<Intent> {
        // A preview opened next starts with the pointer on its cell only.
        self.hover.borrow_mut().card.clear();
        Vec::new()
    }
}

/// The open preview's live pictures (see the module documentation), in the panel's UI so its
/// source can hand them to the painter.
#[derive(Debug)]
pub struct PreviewThumbs {
    thumbs: ThumbSet,
    /// The desk the open preview was last laid out from, to lay it out again when it changes.
    desk: u64,
}

impl Default for PreviewThumbs {
    fn default() -> Self {
        PreviewThumbs {
            thumbs: ThumbSet::with_fps(MAX_THUMBNAIL_FPS),
            desk: 0,
        }
    }
}

impl PreviewThumbs {
    /// The picture of `key`, once its thumbnail was drawn.
    pub fn picture<'a>(&self, key: ThumbKey, capture: &'a CaptureState) -> Option<ThumbImage<'a>> {
        self.thumbs.picture(key, capture)
    }
}

impl Skarn {
    /// The open task preview, if one is: its surface, its output and its group's key.
    fn panel_task_preview(&self) -> Option<(crate::panel::host::ShellId, String, String)> {
        let open = self.panel.ui.popup.as_ref()?;
        match open.popup.id() {
            PopupId::TaskPreview(key) => Some((open.id, open.output.clone(), key)),
            _ => None,
        }
    }

    /// Keeps the open task preview's thumbnails (see the module documentation): one per window
    /// at its picture's size in the output's pixels while it shows, none once it closed; a
    /// preview whose app has no window left closes, one whose desk changed is laid out again.
    /// Called at the end of every `panel_apply`, where previews open and close.
    pub(crate) fn panel_task_preview_sync(&mut self) {
        let now: Duration = self.clock.now().into();
        let Some((surface, output, key)) = self.panel_task_preview() else {
            let preview = &mut self.panel.ui.task_preview;
            preview.thumbs.clear(&mut self.capture);
            return;
        };
        let desk = &self.panel.ui.world.desk;
        let scale = desk.output(&output).map_or(1.0, |facts| facts.scale);
        let pictures = picture_slots(desk, &key);
        if pictures.is_empty() {
            self.panel_apply_intents(vec![Intent::ClosePopup], None);
            self.panel.ui.task_preview.thumbs.clear(&mut self.capture);
            return;
        }
        let generation = desk.generation;
        let slots: Vec<thumbs::Slot> = pictures
            .iter()
            .map(|(key, _, size)| thumbs::Slot {
                key: *key,
                size: size.to_f64().to_physical(scale).to_i32_round(),
            })
            .collect();
        let sources: Vec<(ThumbKey, CaptureSource)> = pictures
            .iter()
            .filter_map(|(key, id, _)| {
                let toplevel = self.capture.toplevel(id)?;
                Some((*key, CaptureSource::Toplevel(toplevel.identifier.clone())))
            })
            .collect();
        let ui = &mut self.panel.ui;
        ui.task_preview.thumbs.update(&mut self.capture, &slots, &sources, now);
        if std::mem::replace(&mut ui.task_preview.desk, generation) != generation {
            ui.bump(&mut self.panel.host, surface);
        }
    }

    /// The capture pass drew thumbnails: the output showing the task preview repaints, so its
    /// pictures move.
    pub(crate) fn panel_task_preview_repaint(&mut self) {
        let Some((_, name, _)) = self.panel_task_preview() else {
            return;
        };
        let output = self.space.outputs().find(|output| output.name() == name).cloned();
        if let Some(output) = output {
            self.schedule_repaint_output(&output);
        }
    }
}

#[cfg(test)]
mod tests {
    use skarn_ipc::Action;
    use skarn_panel_proto::panel::Object;

    use super::*;
    use crate::{
        input::seat_tests::Watchdog,
        panel::{config::PanelConfig, core::model::Staged, fixtures, testkit::PanelHarness},
        ui::kit::{measure::MeasureCache, Prim, WidgetState},
    };

    /// The fixture's world with the preview's stream and player in the model.
    fn world_and_model() -> (World, PanelModel) {
        let mut world = World::new(PanelTheme::default(), PanelConfig::default());
        world.desk = fixtures::desk();
        world.wall = fixtures::wall(Duration::from_secs(10));
        let mut model = fixtures::model();
        fixtures::with_task_media(&mut model, Duration::from_secs(10));
        (world, model)
    }

    /// Konsole's preview (the fixture's focused app: two windows, mpv playing from one).
    fn konsole(model: &PanelModel) -> TaskPreview {
        let apps = model.apps().map(TaskApp::of).collect();
        TaskPreview::new(
            "org.kde.konsole".into(),
            Vec::new(),
            apps,
            Media::of(model),
            SharedHover::default(),
        )
    }

    /// `preview` laid out at its size in `world`.
    fn layout(preview: &TaskPreview, world: &World) -> Frame {
        let theme = world.theme.kit();
        let state = WidgetState::default();
        let mut cache = MeasureCache::new();
        let mut measure = TextMeasure::estimating(&mut cache);
        let mut lcx = LayoutCx {
            theme: &theme,
            state: &state,
            measure: &mut measure,
            now: Duration::from_secs(10),
            host: (1280, 720).into(),
            scale: 1.0,
        };
        let cx = world.cx(fixtures::OUTPUT, None);
        let size = preview.size(&cx, &mut lcx);
        preview.layout(&cx, size, &mut lcx)
    }

    fn click(button: MouseButton) -> PanelActivation {
        PanelActivation::Click { button, double: false }
    }

    #[test]
    fn a_preview_shows_each_window_its_streams_and_players() {
        let (world, model) = world_and_model();
        let preview = konsole(&model);
        let frame = layout(&preview, &world);
        assert_eq!(frame.size.w, CARD_WIDTH);
        // Two windows of 640 × 420: each picture fitted into 336 × 160.
        let pictures: Vec<(Rect, ThumbKey)> = frame
            .prims
            .iter()
            .filter_map(|prim| match prim {
                Prim::Thumb { rect, source, .. } => Some((*rect, *source)),
                _ => None,
            })
            .collect();
        let sizes: Vec<(i32, i32)> = pictures.iter().map(|(r, _)| (r.size.w, r.size.h)).collect();
        assert_eq!(sizes, [(244, 160), (244, 160)]);
        let keys: Vec<ThumbKey> = pictures.iter().map(|(_, key)| *key).collect();
        assert_eq!(keys, [thumb_key("w3"), thumb_key("w6")]);
        let slots: Vec<(ThumbKey, String, (i32, i32))> = picture_slots(&world.desk, "org.kde.konsole")
            .into_iter()
            .map(|(key, id, size)| (key, id, (size.w, size.h)))
            .collect();
        assert_eq!(
            slots,
            [
                (thumb_key("w3"), "w3".to_owned(), (244, 160)),
                (thumb_key("w6"), "w6".to_owned(), (244, 160))
            ],
            "the thumbnails are made at the pictures' sizes"
        );
        // One window alone gets up to 336 × 260.
        let mut alone = groups(&world.desk, &[])
            .into_iter()
            .find(|group| group.key == "firefox")
            .expect("Firefox's group");
        alone.windows.truncate(1);
        assert_eq!(blocks(&alone, 0).0[0].picture.size, (336, 221).into());

        // mpv's stream and player (it runs in the focused Konsole: matched by its pid).
        let cx = world.cx(fixtures::OUTPUT, None);
        let anchors: Vec<(String, Option<String>)> = preview
            .anchors(&cx)
            .into_iter()
            .map(|anchor| (anchor.key, anchor.label))
            .collect();
        let expected: Vec<(String, Option<String>)> = [
            ("task-preview", Some("org.kde.konsole")),
            ("task-preview:window:w3", Some("Konsole 3")),
            ("task-preview:window:w6", Some("Konsole 6")),
            ("task-preview:volume:71", Some("45%")),
            ("task-preview:mute:71", None),
            ("task-preview:player:7", Some("Aurora")),
        ]
        .into_iter()
        .map(|(key, label)| (key.to_owned(), label.map(str::to_owned)))
        .collect();
        assert_eq!(anchors, expected);
        assert!(frame
            .drags
            .iter()
            .any(|drag| drag.id == volume_widget(fixtures::PREVIEW_STREAM)));
        // Every hit of the card keeps the preview open while the pointer is on it.
        assert!(frame.hits.iter().all(|hit| hit.opts == CARD_OPTS));
        // Firefox's own stream (its first window's pid, the mixer's fixture) and no player.
        let other = TaskPreview::new(
            "firefox".into(),
            Vec::new(),
            Vec::new(),
            Media::of(&model),
            SharedHover::default(),
        );
        let (streams, players) = other.owned(&world.desk);
        let streams: Vec<_> = streams.iter().map(|stream| stream.id).collect();
        assert_eq!(streams, [fixtures::FIREFOX_STREAM]);
        assert!(players.is_empty());
        // A playing player redraws its line each second, not more.
        assert_eq!(
            preview.wall_wants(&cx),
            WallWants {
                seconds: true,
                at_unix_ms: None
            }
        );
        let player = model.players().next().expect("mpv").clone();
        // Sampled a minute in at 10 s: at 70 s two minutes of four.
        assert!((progress_at(&player, Duration::from_secs(70)) - 0.5).abs() < 1e-6);
    }

    #[test]
    fn clicks_drags_and_wheels_in_a_preview() {
        let (world, model) = world_and_model();
        let mut preview = konsole(&model);
        layout(&preview, &world);
        let cx = world.cx(fixtures::OUTPUT, None);
        let focus = Intent::Action(Action::FocusWindow {
            id: Some("w6".into()),
            app_id: None,
            title: None,
            raise: true,
            warp_pointer: false,
        });
        assert_eq!(
            preview.activate(&cx, window_widget("w6"), click(MouseButton::Left)),
            [focus, Intent::ClosePopup]
        );
        assert_eq!(
            preview.activate(&cx, window_widget("w3"), click(MouseButton::Middle)),
            [Intent::Action(Action::CloseWindow { id: Some("w3".into()) })]
        );
        let node = fixtures::PREVIEW_STREAM;
        assert_eq!(
            preview.activate(&cx, mute_widget(node), click(MouseButton::Left)),
            [Intent::Helper {
                body: Req::SetMute { node, mute: true },
                target: ReplyTarget::None
            }]
        );
        // A drag sets the control, held until it ends; the slider shows the dragged value.
        let key = ControlKey::Volume(node);
        let intents = preview.activate(&cx, volume_widget(node), PanelActivation::DragStart { x: 7.0, y: 3.0 });
        assert_eq!(
            intents,
            [Intent::SetControl {
                key,
                value: ControlValue::Volume(0.0)
            }]
        );
        let anchors = preview.anchors(&cx);
        let level = anchors.iter().find(|anchor| anchor.key == "task-preview:volume:71");
        assert_eq!(level.and_then(|anchor| anchor.label.as_deref()), Some("0%"));
        assert_eq!(
            preview.activate(&cx, volume_widget(node), PanelActivation::DragEnd),
            [Intent::ReleaseControl(key)]
        );
        // A wheel notch up: a step more than it shows.
        let intents = preview.activate(
            &cx,
            volume_widget(node),
            PanelActivation::Wheel {
                dx: 0.0,
                dy: -15.0,
                v120: Some(-120),
            },
        );
        assert_eq!(
            intents,
            [
                Intent::SetControl {
                    key,
                    value: ControlValue::Volume(0.05)
                },
                Intent::ReleaseControl(key)
            ]
        );
        // A muted stream is unmuted by a drag.
        let mut muted = model.clone();
        let (mut stream, _) = fixtures::task_media(Duration::from_secs(10));
        stream.mute = true;
        muted.stage(Staged::Upsert(Object::AudioNode(stream))).unwrap();
        muted.apply_done().unwrap();
        let mut world = world;
        world.changed = Domain::Audio.set();
        assert!(preview.model_changed(&muted, &world));
        let cx = world.cx(fixtures::OUTPUT, None);
        let intents = preview.activate(
            &cx,
            volume_widget(node),
            PanelActivation::DragStart { x: 200.0, y: 3.0 },
        );
        assert_eq!(
            intents.first(),
            Some(&Intent::Helper {
                body: Req::SetMute { node, mute: false },
                target: ReplyTarget::None
            })
        );
        // The player's play button.
        let (_, player) = fixtures::task_media(Duration::ZERO);
        assert_eq!(
            preview.activate(&cx, player_widget(&player, "play"), click(MouseButton::Left)),
            [Intent::Helper {
                body: Req::Mpris {
                    player: fixtures::PREVIEW_PLAYER,
                    generation: 1,
                    cmd: MprisCmd::PlayPause
                },
                target: ReplyTarget::None
            }]
        );
    }

    /// Whether the open popup is the preview of `key`.
    fn previewing(h: &PanelHarness, key: &str) -> bool {
        h.state
            .panel
            .ui
            .popup
            .as_ref()
            .is_some_and(|open| open.popup.id() == PopupId::TaskPreview(key.into()))
    }

    #[test]
    fn preview_open_close_timing() {
        let Some(mut h) = PanelHarness::new() else {
            return;
        };
        let _watchdog = Watchdog::new("the hover preview");
        let mut app = h.connect();
        let _a = app.window(&mut h, 300, 200);
        let _b = app.window(&mut h, 300, 200);
        h.state.capture_refresh();
        h.turn();
        let key = format!("pid-{}", std::process::id());
        let anchor = format!("task:{key}");

        // 299 ms on the cell: nothing; at 300 ms the preview, with a thumbnail per window.
        h.hover(&anchor, PREVIEW_DELAY - Duration::from_millis(1));
        assert!(h.state.panel.ui.popup.is_none());
        h.advance(Duration::from_millis(1));
        assert!(previewing(&h, &key));
        assert_eq!(h.state.capture.thumbnails().count(), 2);
        let (_, card) = h.anchor("task-preview");
        let (_, cell) = h.anchor(&anchor);
        assert_eq!(
            card.rect.loc.y + card.rect.size.h,
            cell.rect.loc.y - 5,
            "above its cell"
        );
        assert!(!card.state.focused, "it never takes the keyboard");

        // Off the cell (onto the launcher): 249 ms later still there, at 250 ms gone, and its
        // thumbnails with it.
        let launcher = h.anchor_point("launcher");
        h.move_to(launcher);
        h.advance(PREVIEW_GRACE - Duration::from_millis(1));
        assert!(previewing(&h, &key));
        h.advance(Duration::from_millis(1));
        assert!(h.state.panel.ui.popup.is_none());
        assert_eq!(h.state.capture.thumbnails().count(), 0);

        // Back on the cell within the grace: it stays.
        h.hover(&anchor, PREVIEW_DELAY);
        assert!(previewing(&h, &key));
        h.move_to(launcher);
        h.advance(Duration::from_millis(100));
        h.hover(&anchor, Duration::from_millis(400));
        assert!(previewing(&h, &key), "came back within the grace");

        // Onto the card: it stays while the pointer is there, and closes 250 ms after it left.
        let on_card = h.anchor_point("task-preview");
        h.hover_at(on_card, Duration::from_millis(600));
        assert!(previewing(&h, &key), "the card keeps it open");
        h.move_to(launcher);
        h.advance(PREVIEW_GRACE);
        assert!(h.state.panel.ui.popup.is_none());

        // A right click opens the menu instead, and no preview opens while it is open.
        let point = h.anchor_point(&anchor);
        h.click_at(point, MouseButton::Right);
        assert_eq!(h.state.panel.ui.menus.len(), 1);
        h.move_to(launcher);
        h.hover(&anchor, Duration::from_millis(400));
        assert!(h.state.panel.ui.popup.is_none(), "the task menu is open");
    }
}
