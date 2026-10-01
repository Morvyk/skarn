//! The control centre's media card (03 §6.8.5) and the `media` action: the MPRIS players the helper
//! lists (HLP.5), one tab each when there are two or more, the seek slider, the title and artist and
//! the transport buttons over the player's blurred cover.
//!
//! # Which player
//!
//! Playing players come first in the tabs, the rest after them, each group in the order the
//! players appeared (the helper numbers them as they do). The card shows the user's pick while
//! that player exists, else the first playing one, else the first ([`selected`]); the `media`
//! action (`play-pause`, `next`, `previous`, `stop`) acts on the player that rule chooses with no
//! pick ([`Skarn::panel_media_action`]): the tab a user clicked is the card's own.
//!
//! # Position
//!
//! The helper samples a position and the rate at an instant of the monotonic clock; Skarn
//! extrapolates `position + (now − sampled) × rate` while the player plays, clamped to the length
//! ([`position_us`]), and takes a new sample at every upsert. The seek slider is a latest-wins
//! control (`ControlKey::Seek`): while it is held, and for 250 ms after, it shows its own value.

use skarn_panel_proto::panel::{
    ImageId, LoopStatus, MprisCmd, Playback, Player, PlayerCaps, PlayerId, PositionSample, Req,
};
use smithay::input::pointer::CursorIcon;

use super::{clock_card::line, Draw, Part};
use crate::{
    decor::Rgba,
    panel::{
        component::Intent,
        core::{model::PanelModel, ControlKey, ControlValue, ReplyTarget},
        strings,
        theme::PanelText,
    },
    state::Skarn,
    ui::kit::{
        image::ImageKey,
        rect, widget_id,
        widgets::{
            slider::{knob_scale, slider, SliderSpec},
            tabs::{tab_id, tabs_fitted, FITTED_TAB_MAX, TAB_HEIGHT},
        },
        Align, Fit, Font, ImageStyle, Rect, RoundClip, WidgetId,
    },
};

/// The card's size (03 §6.8.1).
pub const CARD: i32 = 263;
/// The room round the card's contents.
const PAD: i32 = 12;
/// The seek slider's height and the caption line under it.
pub const SEEK_H: i32 = 22;
/// The art is drawn this much larger than the card and centred, under a 45 % black scrim.
const ART_SCALE_NUM: i32 = 3;
const ART_SCALE_DEN: i32 = 2;
const SCRIM: Rgba = Rgba::rgba(0, 0, 0, 115);
/// The transport buttons: the round play/pause and the flat ones, and the gap between them.
const PLAY: i32 = 44;
const FLAT: i32 = 34;
const GAP: i32 = 8;

/// The card's parts.
pub(super) const CARD_ID: WidgetId = widget_id("control-centre/media");
const ART: WidgetId = widget_id("control-centre/media/art");
pub const TABS: WidgetId = widget_id("control-centre/media/tabs");
pub const SEEK: WidgetId = widget_id("control-centre/media/seek");
const TIMES: WidgetId = widget_id("control-centre/media/times");
pub const TITLE: WidgetId = widget_id("control-centre/media/title");
pub const ARTIST: WidgetId = widget_id("control-centre/media/artist");
const EMPTY: WidgetId = widget_id("control-centre/media/empty");
pub const SHUFFLE: WidgetId = widget_id("control-centre/media/shuffle");
pub const PREVIOUS: WidgetId = widget_id("control-centre/media/previous");
pub const PLAY_PAUSE: WidgetId = widget_id("control-centre/media/play-pause");
pub const NEXT: WidgetId = widget_id("control-centre/media/next");
pub const LOOP: WidgetId = widget_id("control-centre/media/loop");

/// The Nerd Font glyphs of the transport (`nf-md-shuffle_variant`, `skip_previous`, `play`,
/// `pause`, `skip_next`, `repeat`, `repeat_once`).
const SHUFFLE_GLYPH: &str = "\u{f049f}";
const PREVIOUS_GLYPH: &str = "\u{f04ae}";
const PLAY_GLYPH: &str = "\u{f040a}";
const PAUSE_GLYPH: &str = "\u{f03e4}";
const NEXT_GLYPH: &str = "\u{f04ad}";
const LOOP_GLYPH: &str = "\u{f0456}";
const LOOP_ONCE_GLYPH: &str = "\u{f0458}";

// ---- the players --------------------------------------------------------------------------

/// A player as the card shows it, copied from the helper's when the domain changes.
#[derive(Clone, Debug, PartialEq)]
pub struct PlayerView {
    pub id: PlayerId,
    pub generation: u32,
    /// The player's name, its tab's label.
    pub identity: String,
    pub status: Playback,
    pub loop_status: Option<LoopStatus>,
    pub shuffle: Option<bool>,
    pub can: PlayerCaps,
    pub track_id: String,
    pub title: String,
    /// The artists, "A, B".
    pub artist: String,
    pub length_us: Option<i64>,
    /// The blurred cover, when the helper has sent it.
    pub art: Option<ImageId>,
    pub position: PositionSample,
}

impl PlayerView {
    fn of(player: &Player) -> PlayerView {
        PlayerView {
            id: player.id,
            generation: player.generation,
            identity: player.identity.clone(),
            status: player.status,
            loop_status: player.loop_status,
            shuffle: player.shuffle,
            can: player.can,
            track_id: player.track.id.clone(),
            title: player.track.title.clone(),
            artist: player.track.artists.join(", "),
            length_us: player.track.length_us,
            art: player.track.art_blurred,
            position: player.position,
        }
    }

    /// Whether the position can be sought: the player allows it and the track has a length.
    pub fn seekable(&self) -> bool {
        self.can.contains(PlayerCaps::SEEK) && self.length_us.is_some_and(|length| length > 0)
    }

    /// Whether it plays.
    pub fn playing(&self) -> bool {
        self.status == Playback::Playing
    }
}

/// The players in tab order: the playing ones first, then the rest, each group in the order the
/// players are given (the helper's, which is the order they appeared in).
pub fn ordered(players: &[(PlayerId, Playback)]) -> Vec<PlayerId> {
    let playing = players.iter().filter(|(_, status)| *status == Playback::Playing);
    let rest = players.iter().filter(|(_, status)| *status != Playback::Playing);
    playing.chain(rest).map(|(id, _)| *id).collect()
}

/// The player the card shows among `order` (see [`ordered`]): the user's `pick` while that player
/// exists, else the first playing one, else the first. `playing` says which of them play.
pub fn selected(order: &[PlayerId], playing: impl Fn(PlayerId) -> bool, pick: Option<PlayerId>) -> Option<usize> {
    pick.and_then(|pick| order.iter().position(|id| *id == pick))
        .or_else(|| order.iter().position(|id| playing(*id)))
        .or_else(|| (!order.is_empty()).then_some(0))
}

/// The players of `model` as views, in tab order.
pub fn views(model: &PanelModel) -> Vec<PlayerView> {
    let listed: Vec<&Player> = model.players().collect();
    let states: Vec<(PlayerId, Playback)> = listed.iter().map(|player| (player.id, player.status)).collect();
    ordered(&states)
        .into_iter()
        .filter_map(|id| {
            listed
                .iter()
                .find(|player| player.id == id)
                .map(|player| PlayerView::of(player))
        })
        .collect()
}

/// The player the `media` action acts on: [`selected`] with no pick.
pub fn preferred(model: &PanelModel) -> Option<&Player> {
    let listed: Vec<&Player> = model.players().collect();
    let states: Vec<(PlayerId, Playback)> = listed.iter().map(|player| (player.id, player.status)).collect();
    let order = ordered(&states);
    let playing = |id| {
        listed
            .iter()
            .any(|player| player.id == id && player.status == Playback::Playing)
    };
    let index = selected(&order, playing, None)?;
    listed.into_iter().find(|player| player.id == order[index])
}

/// The position of `player` at `now_mono_us` (`CLOCK_MONOTONIC`, microseconds): the sample, moved
/// on by the time since it at the sample's rate while the player plays, and never past the track's
/// length nor before its start.
pub fn position_us(player: &PlayerView, now_mono_us: u64) -> i64 {
    let sample = player.position;
    let mut position = sample.position_us;
    if player.playing() && sample.rate.is_finite() {
        let elapsed = now_mono_us.saturating_sub(sample.sampled_mono_us) as f64;
        position = position.saturating_add((elapsed * sample.rate) as i64);
    }
    match player.length_us {
        Some(length) if length > 0 => position.clamp(0, length),
        _ => position.max(0),
    }
}

/// What the loop button does next: none, then the playlist, then the track, then none.
pub fn loop_next(current: LoopStatus) -> LoopStatus {
    match current {
        LoopStatus::None => LoopStatus::Playlist,
        LoopStatus::Playlist => LoopStatus::Track,
        LoopStatus::Track => LoopStatus::None,
    }
}

/// A duration as the captions show it: "3:05", "1:02:03".
pub fn clock_text(us: i64) -> String {
    let seconds = us.max(0) / 1_000_000;
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

/// The request that makes `player` do `cmd`.
pub fn command(player: &PlayerView, cmd: MprisCmd) -> Intent {
    Intent::Helper {
        body: Req::Mpris {
            player: player.id,
            generation: player.generation,
            cmd,
        },
        target: ReplyTarget::None,
    }
}

/// The position the slider shows: the control's own while it is held or echoing, else the
/// extrapolated sample.
pub fn shown_position(player: &PlayerView, held: Option<&ControlValue>, now_mono_us: u64) -> i64 {
    match held {
        Some(ControlValue::SeekUs(us)) => *us,
        _ => position_us(player, now_mono_us),
    }
}

/// Where the seek slider's knob is, 0 to 1.
pub fn seek_fraction(position: i64, length: Option<i64>) -> f32 {
    match length {
        Some(length) if length > 0 => (position as f64 / length as f64).clamp(0.0, 1.0) as f32,
        _ => 0.0,
    }
}

/// The microseconds a knob at `fraction` stands for.
pub fn seek_target(fraction: f32, length: i64) -> i64 {
    (f64::from(fraction.clamp(0.0, 1.0)) * length as f64).round() as i64
}

/// The tab label of `player`: its name, `▶ ` in front while it plays.
pub fn tab_label(player: &PlayerView) -> String {
    if player.playing() {
        format!("▶ {}", player.identity)
    } else {
        player.identity.clone()
    }
}

/// The seek slider's rectangle in the card `r`.
pub fn seek_rect(r: Rect) -> Rect {
    rect(r.loc.x + PAD, r.loc.y + 96, r.size.w - 2 * PAD, SEEK_H)
}

// ---- drawing ------------------------------------------------------------------------------

/// One transport button: a disc or flat, its glyph, `enabled`, tinted when `on`. Its elements are
/// there in every state (transparent when off) so a state change damages the button only.
#[allow(clippy::too_many_arguments)]
fn button(
    d: &mut Draw<'_, '_, '_>,
    id: WidgetId,
    part: Part,
    r: Rect,
    glyph: &str,
    font: Font,
    enabled: bool,
    tint: Option<Rgba>,
    filled: bool,
    visible: bool,
) {
    let theme = d.cx.theme;
    let off = Rgba::rgba(0, 0, 0, 0);
    let hovered = enabled && visible && d.ctx.state.hover == Some(id);
    let pressed = hovered && d.ctx.state.pressed == Some(id);
    let round = [r.size.w as f32 / 2.0; 4];
    let fill = if !visible {
        off
    } else if filled {
        let base = theme.accent;
        if hovered && !pressed {
            crate::ui::kit::faded(base, 0.9)
        } else {
            base
        }
    } else if hovered {
        d.ctx.theme.hover_overlay(pressed)
    } else {
        off
    };
    d.frame.fill((id, 0), r, fill, round);
    let colour = if !visible {
        off
    } else if filled {
        theme.on_accent
    } else {
        crate::ui::kit::faded(tint.unwrap_or(theme.text), if enabled { 1.0 } else { 0.4 })
    };
    let h = line(font);
    d.frame.text(
        (id, 1),
        rect(r.loc.x, r.loc.y + (r.size.h - h) / 2, r.size.w, h),
        glyph,
        font,
        colour,
        Align::Centre,
    );
    if enabled && visible {
        d.frame.hit(id, r, CursorIcon::Pointer);
        d.frame.stop(id, r);
        d.parts.insert(id, part);
    }
}

/// The card `r` showing `players[current]`; `pick` is only for the tabs' rectangles.
pub(super) fn draw(d: &mut Draw<'_, '_, '_>, r: Rect, players: &[PlayerView], current: Option<usize>) {
    let theme = d.cx.theme;
    let radius = d.ctx.theme.radius as f32;
    let radii = [radius; 4];
    let player = current.and_then(|index| players.get(index));

    // The cover, oversized and cut to the card, under its scrim; a plain card without one.
    let art = player.and_then(|player| player.art);
    let oversized = rect(
        r.loc.x + r.size.w / 2 - r.size.w * ART_SCALE_NUM / ART_SCALE_DEN / 2,
        r.loc.y + r.size.h / 2 - r.size.h * ART_SCALE_NUM / ART_SCALE_DEN / 2,
        r.size.w * ART_SCALE_NUM / ART_SCALE_DEN,
        r.size.h * ART_SCALE_NUM / ART_SCALE_DEN,
    );
    d.frame.fill((CARD_ID, 0), r, theme.card, radii);
    d.frame.image(
        (ART, 0),
        oversized,
        art.map_or(
            ImageKey::bundled("control-centre/no-art"),
            crate::panel::core::images::key,
        ),
        ImageStyle {
            fit: Fit::Cover,
            round: Some(RoundClip { rect: r, radii }),
            opacity: if art.is_some() { 255 } else { 0 },
            ..ImageStyle::default()
        },
    );
    d.frame.fill(
        (ART, 1),
        r,
        if art.is_some() { SCRIM } else { Rgba::rgba(0, 0, 0, 0) },
        radii,
    );

    let body = theme.font(PanelText::Body);
    let strong = theme.font(PanelText::Strong);
    let caption = theme.font(PanelText::Caption);
    d.frame.text(
        (EMPTY, 0),
        rect(
            r.loc.x + PAD,
            r.loc.y + r.size.h / 2 - line(body) / 2,
            r.size.w - 2 * PAD,
            line(body),
        ),
        if player.is_none() { strings::NOTHING_PLAYING } else { "" },
        body,
        theme.subtext,
        Align::Centre,
    );
    let Some(player) = player else {
        // The controls' places stay (transparent): nothing changes shape when a player appears.
        return;
    };

    // The tabs, when there are two or more players.
    if players.len() >= 2 {
        let labels: Vec<String> = players.iter().map(tab_label).collect();
        let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
        let bar = rect(r.loc.x + PAD, r.loc.y + PAD, r.size.w - 2 * PAD, TAB_HEIGHT);
        tabs_fitted(
            d.frame,
            &d.ctx,
            d.measure,
            TABS,
            bar,
            &refs,
            current.unwrap_or(0),
            FITTED_TAB_MAX,
        );
        for (index, view) in players.iter().enumerate() {
            d.parts.insert(tab_id(TABS, index), Part::Tab(view.id));
        }
    }

    // The seek slider and the times under it.
    let now_us = d.now.as_micros() as u64;
    let held = d.cx.world.controls.get(&ControlKey::Seek(player.id));
    let position = shown_position(player, held, now_us);
    let seek = seek_rect(r);
    let enabled = player.seekable();
    let scale = knob_scale(d.anim, &d.ctx, SEEK, d.now);
    let spec = SliderSpec {
        enabled,
        knob_scale: Some(scale),
        ..SliderSpec::new(seek_fraction(position, player.length_us))
    };
    slider(d.frame, &d.ctx, SEEK, seek, &spec);
    if enabled {
        d.parts.insert(SEEK, Part::Seek(player.id, seek.size.w));
    }
    let (elapsed, remaining) = match player.length_us {
        Some(length) if length > 0 => (clock_text(position), format!("-{}", clock_text(length - position))),
        _ => (String::new(), String::new()),
    };
    let times_y = seek.loc.y + SEEK_H + 1;
    d.frame.text(
        (TIMES, 0),
        rect(seek.loc.x, times_y, seek.size.w / 2, line(caption)),
        &elapsed,
        caption,
        theme.subtext,
        Align::Start,
    );
    d.frame.text(
        (TIMES, 1),
        rect(seek.loc.x + seek.size.w / 2, times_y, seek.size.w / 2, line(caption)),
        &remaining,
        caption,
        theme.subtext,
        Align::End,
    );

    // The title and the artist.
    let title_y = times_y + line(caption) + 12;
    d.frame.text(
        (TITLE, 0),
        rect(r.loc.x + PAD, title_y, r.size.w - 2 * PAD, line(strong)),
        &player.title,
        strong,
        theme.text,
        Align::Centre,
    );
    d.frame.text(
        (ARTIST, 0),
        rect(r.loc.x + PAD, title_y + line(strong), r.size.w - 2 * PAD, line(body)),
        &player.artist,
        body,
        theme.subtext,
        Align::Centre,
    );

    // The transport: shuffle, back, play/pause, forward, loop; a slot is empty (transparent) when
    // the player does not expose it.
    let glyph = theme.font(PanelText::Glyph);
    let big = Font {
        size: (theme.font_size * 22.0 / 13.0).round(),
        ..glyph
    };
    let total = 4 * FLAT + PLAY + 4 * GAP;
    let mut x = r.loc.x + (r.size.w - total) / 2;
    let bottom = r.loc.y + r.size.h - PAD - 4;
    let centre_y = bottom - PLAY / 2;
    let slot = |x: i32, size: i32| rect(x, centre_y - size / 2, size, size);
    let control = player.can.contains(PlayerCaps::CONTROL);
    let shuffle = player.shuffle;
    button(
        d,
        SHUFFLE,
        Part::Shuffle,
        slot(x, FLAT),
        SHUFFLE_GLYPH,
        glyph,
        control,
        (shuffle == Some(true)).then_some(theme.accent),
        false,
        shuffle.is_some(),
    );
    x += FLAT + GAP;
    button(
        d,
        PREVIOUS,
        Part::Previous,
        slot(x, FLAT),
        PREVIOUS_GLYPH,
        big,
        player.can.contains(PlayerCaps::PREVIOUS),
        None,
        false,
        true,
    );
    x += FLAT + GAP;
    let (play_glyph, can_play) = if player.playing() {
        (PAUSE_GLYPH, player.can.contains(PlayerCaps::PAUSE))
    } else {
        (PLAY_GLYPH, player.can.contains(PlayerCaps::PLAY))
    };
    button(
        d,
        PLAY_PAUSE,
        Part::PlayPause,
        slot(x, PLAY),
        play_glyph,
        big,
        can_play,
        None,
        true,
        true,
    );
    x += PLAY + GAP;
    button(
        d,
        NEXT,
        Part::Next,
        slot(x, FLAT),
        NEXT_GLYPH,
        big,
        player.can.contains(PlayerCaps::NEXT),
        None,
        false,
        true,
    );
    x += FLAT + GAP;
    let looping = player.loop_status;
    let loop_glyph = if looping == Some(LoopStatus::Track) {
        LOOP_ONCE_GLYPH
    } else {
        LOOP_GLYPH
    };
    button(
        d,
        LOOP,
        Part::Loop,
        slot(x, FLAT),
        loop_glyph,
        glyph,
        control,
        looping
            .filter(|status| *status != LoopStatus::None)
            .map(|_| theme.accent),
        false,
        looping.is_some(),
    );
}

// ---- the action ---------------------------------------------------------------------------

/// Why the `media` action could not be tried: there is no panel helper to ask.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NoHelper;

impl Skarn {
    /// The `media` action (contract §1.4, docs/IPC.md): `command` on the preferred player
    /// ([`preferred`]), through the helper; `stop` pauses, MPRIS's `Stop` not being offered
    /// ([`mpris_command`]). With no player nothing happens, as the reference says.
    ///
    /// [`mpris_command`]: crate::ipc::actions::mpris_command
    pub(crate) fn panel_media_action(&mut self, command: skarn_ipc::action::MediaCommand) -> Result<(), NoHelper> {
        let core = &self.panel.core;
        if !self.panel.enabled || !core.connected() {
            return Err(NoHelper);
        }
        let Some(player) = preferred(&core.model) else {
            return Ok(());
        };
        let view = PlayerView::of(player);
        let cmd = crate::ipc::actions::mpris_command(command);
        self.panel_apply_intents(vec![self::command(&view, cmd)], None);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::panel::fixtures;

    fn view(status: Playback, position_us: i64, rate: f64, sampled: u64, length: Option<i64>) -> PlayerView {
        let (_, player) = fixtures::task_media(Duration::ZERO);
        PlayerView {
            status,
            length_us: length,
            position: PositionSample {
                position_us,
                rate,
                sampled_mono_us: sampled,
            },
            ..PlayerView::of(&player)
        }
    }

    #[test]
    fn player_order_and_selection() {
        let id = PlayerId;
        // Playing first, each group in the given order.
        let states = [
            (id(1), Playback::Paused),
            (id(2), Playback::Playing),
            (id(3), Playback::Stopped),
            (id(4), Playback::Playing),
        ];
        let order = ordered(&states);
        assert_eq!(order, [id(2), id(4), id(1), id(3)]);
        let playing = |wanted: PlayerId| {
            states
                .iter()
                .any(|(id, status)| *id == wanted && *status == Playback::Playing)
        };
        // The user's pick while it exists; else the first playing; else the first.
        assert_eq!(selected(&order, playing, Some(id(3))), Some(3));
        assert_eq!(selected(&order, playing, Some(id(9))), Some(0));
        assert_eq!(selected(&order, playing, None), Some(0));
        let paused = [id(7), id(8)];
        assert_eq!(selected(&paused, |_| false, None), Some(0));
        assert_eq!(selected(&paused, |wanted| wanted == id(8), None), Some(1));
        assert_eq!(selected(&paused, |_| false, Some(id(8))), Some(1));
        assert_eq!(selected(&[], |_| false, Some(id(1))), None);
    }

    #[test]
    fn position_extrapolation_and_clamp() {
        let length = Some(240_000_000);
        // Playing at rate 1: what elapsed since the sample is added.
        let playing = view(Playback::Playing, 60_000_000, 1.0, 1_000_000, length);
        assert_eq!(position_us(&playing, 1_000_000), 60_000_000);
        assert_eq!(position_us(&playing, 4_500_000), 63_500_000);
        // At another rate.
        let fast = view(Playback::Playing, 60_000_000, 2.0, 1_000_000, length);
        assert_eq!(position_us(&fast, 4_000_000), 66_000_000);
        // Paused and stopped players stand still.
        let paused = view(Playback::Paused, 60_000_000, 1.0, 1_000_000, length);
        assert_eq!(position_us(&paused, 90_000_000), 60_000_000);
        // Never past the length, nor before the start; a clock behind the sample adds nothing.
        assert_eq!(position_us(&playing, 900_000_000), 240_000_000);
        assert_eq!(position_us(&playing, 0), 60_000_000);
        let backwards = view(Playback::Playing, 1_000_000, -1.0, 0, length);
        assert_eq!(position_us(&backwards, 5_000_000), 0);
        // No length: nothing to clamp to but zero.
        let unbounded = view(Playback::Playing, 5_000_000, 1.0, 0, None);
        assert_eq!(position_us(&unbounded, 10_000_000), 15_000_000);
        let nan = view(Playback::Playing, 5_000_000, f64::NAN, 0, None);
        assert_eq!(position_us(&nan, 10_000_000), 5_000_000);

        // The captions and the knob.
        assert_eq!(clock_text(0), "0:00");
        assert_eq!(clock_text(65_400_000), "1:05");
        assert_eq!(clock_text(3_723_000_000), "1:02:03");
        assert_eq!(clock_text(-5), "0:00");
        assert_eq!(seek_fraction(60_000_000, length), 0.25);
        assert_eq!(seek_fraction(300_000_000, length), 1.0);
        assert_eq!(seek_fraction(5, None), 0.0);
        assert_eq!(seek_target(0.25, 240_000_000), 60_000_000);
        assert_eq!(seek_target(2.0, 240_000_000), 240_000_000);
    }

    #[test]
    fn loop_cycle() {
        assert_eq!(loop_next(LoopStatus::None), LoopStatus::Playlist);
        assert_eq!(loop_next(LoopStatus::Playlist), LoopStatus::Track);
        assert_eq!(loop_next(LoopStatus::Track), LoopStatus::None);
    }

    #[test]
    fn a_seek_needs_the_capability_and_a_length() {
        let mut player = view(Playback::Playing, 0, 1.0, 0, Some(1_000_000));
        player.can = PlayerCaps::SEEK;
        assert!(player.seekable());
        player.can = PlayerCaps::PLAY;
        assert!(!player.seekable());
        player.can = PlayerCaps::SEEK;
        player.length_us = None;
        assert!(!player.seekable());
        player.length_us = Some(0);
        assert!(!player.seekable());
    }

    #[test]
    fn the_tabs_mark_the_playing_players() {
        let playing = view(Playback::Playing, 0, 1.0, 0, None);
        assert_eq!(tab_label(&playing), "▶ mpv");
        assert_eq!(tab_label(&view(Playback::Paused, 0, 1.0, 0, None)), "mpv");
    }
}
