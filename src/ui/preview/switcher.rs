//! The window switcher in `skarn --ui-preview`: the real [`Switcher`] shown by the modal manager
//! over the stand-in desktop for 2, 7, 30 and 60 made-up windows (and 150, which scrolls, on the
//! first output), at every output and in sRGB and HDR, with stand-in pictures keyed as the compositor's live thumbnails are. Each is written to
//! `<out-dir>/switcher-<windows>-<scale>x-<sdr|hdr>.png`.
//!
//! Besides the pixels (the model of [`super::check_pixels`], and the pictures the scroll viewport
//! cuts in the 60-window grid) these are checked:
//!
//! * **Appearing.** A switcher opened by keys still held draws nothing and has no scrim before its
//!   delay is over (no element reaches the output: a fullscreen window keeps direct scanout and a
//!   quick tap shows nothing), then the scrim and the card; once it closed they are gone again.
//! * **Damage.** An idle second render damages nothing; Tab damages the two tiles whose ring it
//!   moves and nothing else; the pointer onto another tile damages that tile and the one it took
//!   the ring from.
//! * **The close button.** The tile under the pointer shows its close button, and no other tile
//!   does; the pointer onto the button turns it to the danger colour, keeps the ring where it is
//!   and damages that tile alone. Written for the 7-window grid as
//!   `switcher-7-<scale>x-<sdr|hdr>-close.png`.
//! * **Other outputs.** A second output next to the host shows the scrim and nothing else.
//! * **Answer.** Letting go of Alt answers with the window selected.

use std::{error::Error, path::Path, rc::Rc, time::Duration};

use smithay::{
    backend::renderer::{damage::OutputDamageTracker, Offscreen},
    input::keyboard::ModifiersState,
    output::Output,
    utils::{Logical, Physical, Point, Rectangle, Scale, Size, Transform},
};

use super::{
    backdrop, check_cuts, check_pixels, middle, read, render, scrim, write_png, Pictures, PreviewOutput, Report,
    OUTPUTS, WINDOWS,
};
use crate::{
    capture::CaptureState,
    decor::{physical_rect, Decorations, IconSource, Rgba},
    render::VulkanRenderer,
    ui::{
        card_origin,
        kit::{
            grow,
            paint::{Painter, ThumbImage, ThumbSource},
            widgets::RING_REACH,
            Frame, Theme, ThumbKey, WidgetId, WidgetState,
        },
        switcher::{close_id, first_selection, tile_id, Entry, Hold, Spec, Switcher},
        Activation, DamagedOutputs, Dialog, Modal, ModalOwner, Outcome, Reaction, SwitcherOutcome, Ui, UiCommand,
        UiKey,
    },
};

/// How many windows the scenes offer.
const COUNTS: [usize; 5] = [2, 7, 30, 60, SCROLLING];

/// So many windows that the smallest tiles do not fit the output: the grid scrolls. Rendered for the
/// first output only, which keeps the PNGs few.
const SCROLLING: usize = 150;

/// The delay of the pending switcher the appearing check opens.
const DELAY: Duration = Duration::from_millis(150);

/// The made-up window `index`: the sample windows in turn, titled apart.
fn entry(index: usize) -> Entry {
    let window = &WINDOWS[index % WINDOWS.len()];
    Entry {
        identifier: format!("uipreview{index:023}"),
        title: if index < WINDOWS.len() {
            window.title.into()
        } else {
            format!("{} ({})", window.title, index / WINDOWS.len() + 1)
        },
        icon: IconSource {
            app_id: window.app_id.into(),
            ..IconSource::default()
        },
        minimized: index % 5 == 4,
    }
}

fn entries(count: usize) -> Vec<Entry> {
    (0..count).map(entry).collect()
}

/// The stand-in pictures of `count` windows, in the shapes of the sample windows.
fn pictures(count: usize) -> Vec<(ThumbKey, Size<i32, Physical>, Rgba)> {
    (0..count)
        .map(|index| {
            let window = &WINDOWS[index % WINDOWS.len()];
            let size = window.picture.unwrap_or((368, 230));
            (ThumbKey(tile_id(&entry(index).identifier)), size.into(), window.colour)
        })
        .collect()
}

/// The switcher as the manager shows it, with stand-in pictures for the compositor's.
struct Standins {
    switcher: Switcher,
    pictures: Rc<Pictures>,
}

impl Dialog for Standins {
    fn layout(&self, theme: &Theme, state: &WidgetState, host: Size<i32, Logical>) -> Frame {
        self.switcher.layout(theme, state, host)
    }

    fn shown(&mut self, state: &mut WidgetState, now: Duration) {
        self.switcher.shown(state, now);
    }

    fn key(&mut self, key: &UiKey, state: &mut WidgetState, now: Duration) -> Reaction {
        self.switcher.key(key, state, now)
    }

    fn modifiers_released(&mut self, mods: &ModifiersState, now: Duration) -> Reaction {
        self.switcher.modifiers_released(mods, now)
    }

    fn hover_changed(&mut self, hover: Option<WidgetId>) -> bool {
        self.switcher.hover_changed(hover)
    }

    fn selection(&self) -> Option<WidgetId> {
        self.switcher.selection()
    }

    fn repeats(&self, key: &UiKey) -> bool {
        self.switcher.repeats(key)
    }

    fn cycle(&mut self, backward: bool) -> Option<Reaction> {
        self.switcher.cycle(backward)
    }

    fn done(&mut self) -> Option<Outcome> {
        self.switcher.done()
    }

    fn activate(&mut self, id: WidgetId, how: Activation, now: Duration) -> Reaction {
        self.switcher.activate(id, how, now)
    }

    fn tick(&mut self, now: Duration) -> bool {
        self.switcher.tick(now)
    }

    fn take_damage(&mut self) -> DamagedOutputs {
        self.switcher.take_damage()
    }

    fn scrim(&self) -> bool {
        self.switcher.scrim()
    }

    fn thumbnail<'a>(&'a self, key: ThumbKey, _capture: Option<&'a CaptureState>) -> Option<ThumbImage<'a>> {
        self.pictures.thumbnail(key)
    }
}

/// Alt, as held when Alt+Tab opened the switcher.
fn alt() -> ModifiersState {
    ModifiersState {
        alt: true,
        ..ModifiersState::default()
    }
}

/// How the previews open a switcher: with Alt held and no delay.
fn spec() -> Spec {
    Spec {
        delay: Duration::ZERO,
        hold: Hold::of(&alt()),
        columns_max: None,
        show_titles: true,
        host: None,
    }
}

/// A modal manager showing a switcher of `count` windows on `host` (at the origin of the global
/// space), opened with Alt held and `delay` to wait: the first Tab has gone to the next window.
/// The pointer is placed over the middle of the output, as the compositor does when it shows a
/// dialog.
fn manager(count: usize, delay: Duration, pictures: &Rc<Pictures>, theme: &Theme, host: &Output) -> Ui {
    let spec = Spec { delay, ..spec() };
    let switcher = Switcher::new(spec, entries(count), first_selection(count, true, false));
    let dialog = Standins {
        switcher,
        pictures: pictures.clone(),
    };
    let mut ui = Ui::default();
    ui.enqueue(Modal::new(dialog), ModalOwner::Switcher, None);
    let entry = ui.next_entry().expect("the switcher was queued");
    ui.begin(None);
    ui.show(entry, host, theme.clone(), Duration::ZERO);
    ui.take_commands();
    ui
}

/// Renders the switchers for every output and mode, checks them and writes their PNGs.
pub(super) fn run(
    renderer: &mut VulkanRenderer,
    deco: &mut Decorations,
    theme: &Theme,
    dir: &Path,
    report: &mut Report,
) -> Result<(), Box<dyn Error>> {
    for count in COUNTS {
        renderer.set_output_color(crate::color::OutputColorState::SDR);
        let pictures = Rc::new(Pictures::new(renderer, &pictures(count))?);
        for (size, scale) in OUTPUTS
            .into_iter()
            .take(if count == SCROLLING { 1 } else { OUTPUTS.len() })
        {
            for hdr in [false, true] {
                let output = PreviewOutput::new(size.into(), scale, hdr);
                preview(renderer, deco, theme, count, &output, &pictures, dir, report)?;
            }
        }
    }
    Ok(())
}

/// The tile of window `index`: its focus stop's rectangle in the card.
fn tile(frame: &Frame, index: usize) -> Rectangle<i32, Logical> {
    frame
        .stop_of(tile_id(&entry(index).identifier))
        .expect("the tile is laid out")
        .rect
}

/// What the tile of window `index` may damage, output-local: the tile and the rings round it.
fn tile_area(frame: &Frame, origin: Point<i32, Logical>, index: usize, scale: Scale<f64>) -> Rectangle<i32, Physical> {
    physical_rect(origin, grow(tile(frame, index), RING_REACH + 1), scale)
}

#[allow(clippy::too_many_arguments)]
fn preview(
    renderer: &mut VulkanRenderer,
    deco: &mut Decorations,
    theme: &Theme,
    count: usize,
    output: &PreviewOutput,
    pictures: &Rc<Pictures>,
    dir: &Path,
    report: &mut Report,
) -> Result<(), Box<dyn Error>> {
    let name = output.name(&format!("switcher-{count}"));
    let host = output.logical();
    let scale = Scale::from(output.scale);
    let host_output = output.output("PREVIEW-1", (0, 0).into());
    let other_output = output.output("PREVIEW-2", (host.w, 0).into());
    let host_area = Rectangle::from_size(host);

    // A switcher that pends draws nothing: no card, no scrim, so no element is in front of what is
    // on the output (a fullscreen window stays on its plane, a quick tap shows nothing). When its
    // delay is over it draws the card and the scrim, and when it closes (Alt up) they are gone.
    renderer.set_output_color(output.color);
    let mut ui = manager(count, DELAY, pictures, theme, &host_output);
    let pending = ui.output_elements(&host_output, renderer, deco, None, scale, &output.color);
    ui.tick(DELAY);
    ui.take_commands();
    let shown = ui.output_elements(&host_output, renderer, deco, None, scale, &output.color);
    ui.modifiers_changed(&ModifiersState::default());
    let answer = ui.take_commands().into_iter().find_map(|command| match command {
        UiCommand::Answer(owner, outcome) => Some((owner, outcome)),
        _ => None,
    });
    let selected = entry(first_selection(count, true, false)).identifier;
    ui.end();
    let closed = ui.output_elements(&host_output, renderer, deco, None, scale, &output.color);
    report.check(
        &format!("{name}: it appears after its delay and goes with Alt"),
        pending.is_empty()
            && shown.len() > 1
            && closed.is_empty()
            && answer
                == Some((
                    ModalOwner::Switcher,
                    Outcome::Switcher(SwitcherOutcome::Activate(selected)),
                )),
        format!(
            "{} elements pending, {} shown, {} closed, answer {answer:?}",
            pending.len(),
            shown.len(),
            closed.len()
        ),
    );

    // The switcher that shows: opened with Alt held, the delay over.
    let mut ui = manager(count, DELAY, pictures, theme, &host_output);
    ui.tick(DELAY);
    ui.take_commands();
    let state = ui.widget_state().cloned().unwrap_or_default();
    let frame = model_at(theme, host, count, first_selection(count, true, false), &state);
    let origin = card_origin(host, frame.size);
    let behind = backdrop(host);
    let dimmed = scrim(theme, host);
    let scrolls = frame.scrolls.first().is_some_and(|area| area.max_offset() > 0);
    report.check(
        &format!("{name}: the card"),
        frame.stops.len() == count && frame.size.w <= host.w && frame.size.h <= host.h,
        format!(
            "{} tiles on a card {}x{} of an output {}x{}, scrolls {scrolls}",
            frame.stops.len(),
            frame.size.w,
            frame.size.h,
            host.w,
            host.h
        ),
    );

    let mut backdrop_painter = Painter::new();
    let mut paint = |ui: &mut Ui, renderer: &mut VulkanRenderer, deco: &mut Decorations, on: &Output| {
        let mut elements = ui.output_elements(on, renderer, deco, None, scale, &output.color);
        let dialog = elements.len();
        elements.extend(backdrop_painter.elements(
            &behind,
            (0, 0).into(),
            scale,
            renderer,
            deco,
            &**pictures,
            &output.color,
        ));
        (elements, dialog)
    };
    let mut target = renderer.create_buffer(output.fourcc(), (output.size.w, output.size.h).into())?;
    let mut tracker = OutputDamageTracker::new(output.size, scale, Transform::Normal);

    let (elements, dialog) = paint(&mut ui, renderer, deco, &host_output);
    let damage = render(renderer, &mut tracker, &mut target, 0, &elements)?;
    report.check(
        &format!("{name}: first render"),
        damage.is_some() && dialog > 1,
        format!("{} elements, {dialog} of them the switcher's", elements.len()),
    );
    let pixels = read(renderer, &target, output.fourcc())?;
    let under = [(&behind, (0, 0).into()), (&dimmed, (0, 0).into())];
    check_pixels(
        &name,
        output,
        &pixels,
        &[under[0], under[1], (&frame, origin)],
        pictures,
        report,
    );
    check_cuts(&name, output, &pixels, &frame, origin, &under, pictures, report);
    let path = dir.join(format!("{name}.png"));
    write_png(&path, output, &pixels)?;
    println!("wrote {}", path.display());

    // Drawn again, nothing changed: nothing is damaged.
    let (elements, _) = paint(&mut ui, renderer, deco, &host_output);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?;
    report.check(
        &format!("{name}: idle second render"),
        damage.is_none(),
        format!("damage {damage:?}"),
    );

    // Tab: the ring moves from one tile to the next, and only those two tiles are damaged.
    let inside = |damage: &[Rectangle<i32, Physical>], allowed: &[Rectangle<i32, Physical>]| {
        let area = |r: Option<Rectangle<i32, Physical>>| r.map_or(0, |r| i64::from(r.size.w) * i64::from(r.size.h));
        damage
            .iter()
            .all(|rect| allowed.iter().map(|a| area(rect.intersection(*a))).sum::<i64>() == area(Some(*rect)))
    };
    let from = first_selection(count, true, false);
    let to = (from + 1) % count;
    let moved = ui.cycle(false);
    let (elements, _) = paint(&mut ui, renderer, deco, &host_output);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?.unwrap_or_default();
    let allowed = [
        tile_area(&frame, origin, from, scale),
        tile_area(&frame, origin, to, scale),
    ];
    let focus = ui.widget_state().and_then(|state| state.focused);
    report.check(
        &format!("{name}: Tab moves the ring"),
        moved && focus == Some(tile_id(&entry(to).identifier)) && !damage.is_empty() && inside(&damage, &allowed),
        format!("damage {damage:?} within {allowed:?}"),
    );
    let pixels = read(renderer, &target, output.fourcc())?;
    let state = ui.widget_state().cloned().unwrap_or_default();
    let moved_frame = model_at(theme, host, count, to, &state);
    check_pixels(
        &format!("{name} after Tab"),
        output,
        &pixels,
        &[under[0], under[1], (&moved_frame, origin)],
        pictures,
        report,
    );

    // The pointer moves onto another tile: it takes the ring, and only the two tiles are damaged.
    let target_tile = (to + 1) % count;
    if let Some(hit) = frame
        .hits
        .iter()
        .find(|hit| hit.id == tile_id(&entry(target_tile).identifier))
    {
        ui.pointer_motion(origin.to_f64() + middle(hit.rect), Some(host_area));
    }
    let (elements, _) = paint(&mut ui, renderer, deco, &host_output);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?.unwrap_or_default();
    let allowed = [
        tile_area(&frame, origin, to, scale),
        tile_area(&frame, origin, target_tile, scale),
    ];
    let focus = ui.widget_state().and_then(|state| state.focused);
    report.check(
        &format!("{name}: the pointer takes the ring"),
        focus == Some(tile_id(&entry(target_tile).identifier)) && !damage.is_empty() && inside(&damage, &allowed),
        format!("damage {damage:?} within {allowed:?}"),
    );

    // The tile under the pointer shows its close button, and no other does.
    let pointed = entry(target_tile).identifier;
    let state = ui.widget_state().cloned().unwrap_or_default();
    let pointed_frame = model_at(theme, host, count, target_tile, &state);
    // A button's parts are always there, transparent until it shows.
    let buttons = (0..count)
        .filter(|index| {
            let close = close_id(&entry(*index).identifier);
            pointed_frame.prims.iter().any(|prim| match prim {
                crate::ui::kit::Prim::Fill { key, color, .. } => key.0 == close && color.a > 0,
                _ => false,
            })
        })
        .collect::<Vec<usize>>();
    if state.hover == Some(tile_id(&pointed)) {
        report.check(
            &format!("{name}: the tile under the pointer has a close button"),
            buttons == [target_tile],
            format!("tiles with a close button drawn: {buttons:?}, the pointer is on {target_tile}"),
        );
        let pixels = read(renderer, &target, output.fourcc())?;
        check_pixels(
            &format!("{name} under the pointer"),
            output,
            &pixels,
            &[under[0], under[1], (&pointed_frame, origin)],
            pictures,
            report,
        );
        // Onto the button: it turns, the ring stays, and nothing but its tile is drawn again.
        let close = close_id(&pointed);
        if let Some(hit) = pointed_frame.hits.iter().rev().find(|hit| hit.id == close) {
            ui.pointer_motion(origin.to_f64() + middle(hit.rect), Some(host_area));
        }
        let (elements, _) = paint(&mut ui, renderer, deco, &host_output);
        let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?.unwrap_or_default();
        let allowed = [tile_area(&frame, origin, target_tile, scale)];
        let state = ui.widget_state().cloned().unwrap_or_default();
        report.check(
            &format!("{name}: the pointer on the close button"),
            state.hover == Some(close)
                && state.focused == Some(tile_id(&pointed))
                && !damage.is_empty()
                && inside(&damage, &allowed),
            format!("hover on the button {}, damage {damage:?} within {allowed:?}", state.hover == Some(close)),
        );
        let pixels = read(renderer, &target, output.fourcc())?;
        let hot_frame = model_at(theme, host, count, target_tile, &state);
        check_pixels(
            &format!("{name} on the close button"),
            output,
            &pixels,
            &[under[0], under[1], (&hot_frame, origin)],
            pictures,
            report,
        );
        if count == 7 {
            let path = dir.join(format!("{name}-close.png"));
            write_png(&path, output, &pixels)?;
            println!("wrote {}", path.display());
        }
    }

    // The other output: the scrim over the desktop, and nothing else.
    let mut other = renderer.create_buffer(output.fourcc(), (output.size.w, output.size.h).into())?;
    let mut other_tracker = OutputDamageTracker::new(output.size, scale, Transform::Normal);
    let (elements, dialog) = paint(&mut ui, renderer, deco, &other_output);
    render(renderer, &mut other_tracker, &mut other, 0, &elements)?;
    report.check(
        &format!("{name}: other output"),
        dialog == 1,
        format!("{dialog} elements of the manager's (the scrim)"),
    );
    let pixels = read(renderer, &other, output.fourcc())?;
    check_pixels(
        &format!("{name} other output"),
        output,
        &pixels,
        &under,
        pictures,
        report,
    );
    Ok(())
}

/// The card with window `selected` selected, in `state` (what the manager keeps).
fn model_at(theme: &Theme, host: Size<i32, Logical>, count: usize, selected: usize, state: &WidgetState) -> Frame {
    let mut model = Switcher::new(spec(), entries(count), selected);
    model.shown(&mut WidgetState::default(), Duration::ZERO);
    model.layout(theme, state, host)
}
