//! The workspace pills (03 §6.3, U3; Q `bar/Workspaces.qml`): one pill per regular workspace of
//! the bar's output, right after the launcher.
//!
//! The pills read Skarn's own model through the [`DeskView`](super::desk::DeskView) (the IPC's
//! workspace list), so they follow every way a workspace changes: a pill, `Super+1…9`, `skarn
//! msg`, a window moved. A click shows the pill's workspace on the bar's output; the wheel over
//! the pills steps through that output's list without wrapping.
//!
//! In a bar that is a column the pills run down it: each is [`PILL_WIDTH`] across and as long as
//! it is wide in a row (the active one longer), and the wheel works over the bar's whole width.
//!
//! The active pill is wider, and its width moves over 150 ms whenever another workspace becomes
//! the active one. The bar asks every item for its width through `&self`, so the room the pills
//! take is the settled one (one active pill, however far the tween got: a switch never moves
//! the divider or the opened apps); the tween lives in the bar surface's [`AnimState`], which
//! the layout borrows, and the pills share out their room as it says. While it runs the surface
//! is laid out again every frame (`PanelUi::next_change`).

use skarn_ipc::action::{Action, OutputRef, WorkspaceRef};
use smithay::input::pointer::CursorIcon;

use super::{
    bar::{BarItem, Slot, SlotPlace},
    component::{BarPaint, Component, Cx, Intent, PanelActivation, World},
    host::{AnchorSpec, AnchorState, MouseButton},
    strings,
    theme::PanelText,
};
use crate::ui::kit::{
    measure::TextMeasure,
    rect,
    time::{AnimState, Motion},
    widget_id, Align, HitOpts, WidgetId,
};

/// A pill's height, the gap between pills, and a pill's width (the active one wider).
pub const PILL_HEIGHT: i32 = 22;
pub const PILL_GAP: i32 = 4;
pub const PILL_WIDTH: i32 = 24;
pub const PILL_ACTIVE_WIDTH: i32 = 34;
/// A pill's corner radius (03 C7: buttons and cells).
const PILL_RADIUS: f32 = 4.0;
/// How a pill's width moves: 150 ms, out-cubic (Q `bar/Workspaces.qml`), as a task indicator's.
const WIDTH_MOTION: Motion = Motion::INDICATOR;

/// A pill as the bar of one output shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pill {
    /// The workspace's id (`"3"`), its anchor's key after `pill:`.
    pub id: String,
    pub number: Option<u32>,
    pub name: Option<String>,
    /// `name` if set, else the number.
    pub label: String,
    pub active: bool,
    pub urgent: bool,
    pub windows: u32,
}

impl Pill {
    /// The pill's widget.
    pub fn widget(&self) -> WidgetId {
        pill_widget(&self.id)
    }

    /// Its settled width.
    pub fn width(&self) -> i32 {
        if self.active {
            PILL_ACTIVE_WIDTH
        } else {
            PILL_WIDTH
        }
    }

    /// The reference `focus-workspace` takes: its number, else its name.
    fn reference(&self) -> Option<WorkspaceRef> {
        match (self.number, &self.name) {
            (Some(number), _) => Some(WorkspaceRef::Number(number)),
            (None, Some(name)) => Some(WorkspaceRef::Name(name.clone())),
            (None, None) => None,
        }
    }
}

/// The widget of the pill of workspace `id` (`"3"`).
pub fn pill_widget(id: &str) -> WidgetId {
    widget_id(&format!("bar/pill/{id}"))
}

/// The pills of `output` (03 §6.3): its regular workspaces, numbered ones first by number, then
/// named ones without a number in the order they were made; special workspaces never (Q
/// `shouldDisplay`).
pub fn pills(world: &World, output: &str) -> Vec<Pill> {
    let mut pills: Vec<Pill> = world
        .desk
        .workspaces
        .iter()
        .filter(|workspace| !workspace.special && workspace.output.as_deref() == Some(output))
        .map(|workspace| Pill {
            id: workspace.id.clone(),
            number: workspace.number,
            name: workspace.name.clone(),
            label: workspace.label.clone(),
            active: workspace.active,
            urgent: workspace.urgent,
            windows: workspace.windows,
        })
        .collect();
    // Stable: the named ones keep the desk's order, which is the order they were made in.
    pills.sort_by_key(|pill| (pill.number.is_none(), pill.number));
    pills
}

/// The room `pills` take settled: every pill's width and the gaps between them.
fn settled_width(pills: &[Pill]) -> i32 {
    if pills.is_empty() {
        return 0;
    }
    pills.iter().map(Pill::width).sum::<i32>() + PILL_GAP * (pills.len() as i32 - 1)
}

/// The pills' left edges and widths in `room` logical pixels from `x`, as their tweens in `anim`
/// stand at `now`. The tweens are shared out over the room: two pills swapping widths from one
/// instant always fill it exactly, and a switch that interrupted another scales to fit rather than
/// overrunning the divider. Edges are rounded from the running total, so the pills stay exactly
/// `PILL_GAP` apart and the last one ends at the room's end.
fn pill_spans(pills: &[Pill], x: i32, room: i32, anim: &mut AnimState, now: std::time::Duration) -> Vec<(i32, i32)> {
    if pills.is_empty() {
        return Vec::new();
    }
    let widths: Vec<f32> = pills
        .iter()
        .map(|pill| anim.value((pill.widget(), 0), pill.width() as f32, WIDTH_MOTION, now))
        .collect();
    let gaps = PILL_GAP * (pills.len() as i32 - 1);
    let total: f32 = widths.iter().sum();
    let fit = (room - gaps).max(0) as f32;
    let factor = if total > 0.0 { fit / total } else { 0.0 };
    let mut spans = Vec::with_capacity(pills.len());
    let mut run = 0.0f32;
    for (index, width) in widths.iter().enumerate() {
        let left = x + (run * factor).round() as i32 + PILL_GAP * index as i32;
        run += width;
        let right = x + (run * factor).round() as i32 + PILL_GAP * index as i32;
        spans.push((left, (right - left).max(0)));
    }
    spans
}

/// The workspace pills (see the module documentation).
#[derive(Debug, Default)]
pub struct Pills {
    /// What every output's pills showed at the last look, to tell whether the desk's change
    /// changed the bar.
    shown: Vec<(String, Vec<Pill>)>,
}

impl Pills {
    fn all(world: &World) -> Vec<(String, Vec<Pill>)> {
        world
            .desk
            .outputs
            .iter()
            .map(|output| (output.name.clone(), pills(world, &output.name)))
            .collect()
    }
}

impl Component for Pills {
    fn slot(&self) -> Slot {
        Slot::Pills
    }

    fn bar_item(&self, cx: &Cx<'_>, _measure: &mut TextMeasure<'_>) -> Option<BarItem> {
        if !cx.config.workspace_pills {
            return None;
        }
        let pills = pills(cx.world, cx.output);
        (!pills.is_empty()).then(|| BarItem::Fixed(settled_width(&pills)))
    }

    fn draw_bar(&self, cx: &Cx<'_>, place: &SlotPlace, paint: &mut BarPaint<'_>) {
        let theme = cx.theme;
        let pills = pills(cx.world, cx.output);
        let vertical = paint.vertical;
        // Along the bar: x and widths in a row, y and heights in a column.
        let (start, room) = if vertical {
            (place.rect.loc.y, place.rect.size.h)
        } else {
            (place.rect.loc.x, place.rect.size.w)
        };
        let spans = pill_spans(&pills, start, room, paint.anim, paint.now);
        let y = place.rect.loc.y + (place.rect.size.h - PILL_HEIGHT) / 2;
        let column_x = place.rect.loc.x + (place.rect.size.w - PILL_WIDTH) / 2;
        let last = pills.len().saturating_sub(1);
        for (index, (pill, (x, width))) in pills.iter().zip(spans).enumerate() {
            let id = pill.widget();
            let r = if vertical {
                rect(column_x, x, PILL_WIDTH, width)
            } else {
                rect(x, y, width, PILL_HEIGHT)
            };
            let (fill, text) = if pill.active {
                (theme.accent, theme.on_accent)
            } else if pill.urgent {
                (theme.negative, theme.text)
            } else if paint.state.hover == Some(id) {
                (theme.card_hover, theme.text)
            } else {
                (theme.card, theme.text)
            };
            paint.frame.fill((id, 0), r, fill, [PILL_RADIUS; 4]);
            let mut font = theme.font(PanelText::Caption);
            font.bold = pill.active;
            paint.frame.text((id, 1), r, &pill.label, font, text, Align::Centre);
            // The whole bar's height is the target, the screen edge included (03 §1.5), and the
            // gap after a pill is its own, so the wheel works anywhere over the pills.
            let reach = if index < last { width + PILL_GAP } else { width };
            let target = if vertical {
                rect(place.rect.loc.x, x, place.rect.size.w, reach)
            } else {
                rect(x, place.rect.loc.y, reach, place.rect.size.h)
            };
            paint.frame.hit_with(
                id,
                target,
                CursorIcon::Pointer,
                HitOpts {
                    tooltip: true,
                    ..HitOpts::default()
                },
            );
        }
    }

    fn bar_anchors(&self, cx: &Cx<'_>) -> Vec<AnchorSpec> {
        pills(cx.world, cx.output)
            .into_iter()
            .map(|pill| {
                AnchorSpec::widget(format!("pill:{}", pill.id), pill.widget())
                    .label(pill.label.clone())
                    .state(AnchorState {
                        selected: pill.active,
                        ..AnchorState::default()
                    })
            })
            .collect()
    }

    fn owns(&self, widget: WidgetId) -> bool {
        self.shown
            .iter()
            .flat_map(|(_, pills)| pills)
            .any(|pill| pill.widget() == widget)
    }

    fn activate(&mut self, cx: &Cx<'_>, widget: WidgetId, how: PanelActivation) -> Vec<Intent> {
        let pills = pills(cx.world, cx.output);
        let Some(index) = pills.iter().position(|pill| pill.widget() == widget) else {
            return Vec::new();
        };
        let active = || pills.iter().position(|pill| pill.active).unwrap_or(index);
        let target = match how {
            PanelActivation::Click {
                button: MouseButton::Left,
                ..
            } => Some(index),
            // Down is the next one, up the previous, without wrapping (Q `:57-66`); sideways,
            // middle and right do nothing.
            PanelActivation::Wheel { dy, .. } if dy > 0.0 => Some(active() + 1).filter(|next| *next < pills.len()),
            PanelActivation::Wheel { dy, .. } if dy < 0.0 => active().checked_sub(1),
            _ => None,
        };
        let Some(workspace) = target.and_then(|target| pills.get(target)).and_then(Pill::reference) else {
            return Vec::new();
        };
        vec![Intent::Action(Action::FocusWorkspace {
            workspace,
            output: Some(OutputRef::Name(cx.output.to_owned())),
        })]
    }

    fn tooltip(&self, cx: &Cx<'_>, widget: WidgetId) -> Option<String> {
        let pill = pills(cx.world, cx.output)
            .into_iter()
            .find(|pill| pill.widget() == widget)?;
        Some(strings::pill_tooltip(pill.number, pill.name.as_deref(), pill.windows))
    }

    fn desk_changed(&mut self, world: &World) -> bool {
        let now = Pills::all(world);
        let changed = now != self.shown;
        self.shown = now;
        changed
    }

    fn config_changed(&mut self, world: &World) {
        self.shown = Pills::all(world);
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use skarn_ipc::model::Workspace;
    use smithay::utils::Size;

    use super::*;
    use crate::{
        panel::{fixtures, theme::PanelTheme},
        ui::kit::{Frame, Rect, WidgetState},
    };

    fn world() -> World {
        let mut world = World::new(PanelTheme::default(), Default::default());
        world.desk = fixtures::desk();
        world
    }

    fn workspace(id: &str, number: Option<u32>, name: Option<&str>, output: &str) -> Workspace {
        Workspace {
            id: id.into(),
            number,
            name: name.map(str::to_owned),
            label: name.map_or_else(|| id.to_owned(), str::to_owned),
            output: Some(output.into()),
            ..Workspace::default()
        }
    }

    fn click() -> PanelActivation {
        PanelActivation::Click {
            button: MouseButton::Left,
            double: false,
        }
    }

    fn wheel(dx: f64, dy: f64) -> PanelActivation {
        PanelActivation::Wheel { dx, dy, v120: None }
    }

    fn focus(workspace: WorkspaceRef) -> Vec<Intent> {
        vec![Intent::Action(Action::FocusWorkspace {
            workspace,
            output: Some(OutputRef::Name(fixtures::OUTPUT.into())),
        })]
    }

    #[test]
    fn pills_for_output_sorted_numbered_then_named() {
        let mut world = world();
        world.desk.workspaces = vec![
            workspace("web", None, Some("web"), fixtures::OUTPUT),
            workspace("3", Some(3), None, fixtures::OUTPUT),
            workspace("mail", None, Some("mail"), fixtures::OUTPUT),
            workspace("1", Some(1), Some("term"), fixtures::OUTPUT),
            workspace("2", Some(2), None, "ELSEWHERE"),
        ];
        let shown = pills(&world, fixtures::OUTPUT);
        let ids: Vec<&str> = shown.iter().map(|pill| pill.id.as_str()).collect();
        assert_eq!(ids, ["1", "3", "web", "mail"], "numbered by number, then named as made");
        let labels: Vec<&str> = shown.iter().map(|pill| pill.label.as_str()).collect();
        assert_eq!(labels, ["term", "3", "web", "mail"], "the name if set, else the number");
        let elsewhere: Vec<String> = pills(&world, "ELSEWHERE").into_iter().map(|pill| pill.id).collect();
        assert_eq!(elsewhere, ["2"], "each bar shows its own output's");
        assert!(pills(&world, "NOWHERE").is_empty());

        // The fixture: 1 to 4, 2 active and 3 urgent.
        let world = self::world();
        let shown = pills(&world, fixtures::OUTPUT);
        let ids: Vec<&str> = shown.iter().map(|pill| pill.id.as_str()).collect();
        assert_eq!(ids, ["1", "2", "3", "4"]);
        assert!(shown[1].active && shown[2].urgent);
    }

    #[test]
    fn special_never_shown() {
        let mut world = world();
        let mut special = workspace("special:magic", None, Some("magic"), fixtures::OUTPUT);
        special.special = true;
        special.active = true;
        world.desk.workspaces = vec![special, workspace("1", Some(1), None, fixtures::OUTPUT)];
        let ids: Vec<String> = pills(&world, fixtures::OUTPUT)
            .into_iter()
            .map(|pill| pill.id)
            .collect();
        assert_eq!(ids, ["1"]);
        // The fixture has one too.
        assert!(pills(&self::world(), fixtures::OUTPUT)
            .iter()
            .all(|pill| !pill.id.starts_with("special:")));
    }

    #[test]
    fn wheel_moves_without_wrap() {
        let mut world = world();
        let mut item = Pills::default();
        item.desk_changed(&world);
        let over = pills(&world, fixtures::OUTPUT)[0].widget();
        {
            // From the active 2: down is 3, up is 1, whichever pill the pointer is over.
            let cx = world.cx(fixtures::OUTPUT, None);
            assert_eq!(
                item.activate(&cx, over, wheel(0.0, 10.0)),
                focus(WorkspaceRef::Number(3))
            );
            assert_eq!(
                item.activate(&cx, over, wheel(0.0, -10.0)),
                focus(WorkspaceRef::Number(1))
            );
            // Sideways only: nothing.
            assert!(item.activate(&cx, over, wheel(10.0, 0.0)).is_empty());
        }
        let set_active = |world: &mut World, active: &str| {
            for workspace in &mut world.desk.workspaces {
                workspace.active = workspace.id == active;
            }
        };
        // At the first, up goes nowhere; at the last, down goes nowhere.
        set_active(&mut world, "1");
        assert!(item
            .activate(&world.cx(fixtures::OUTPUT, None), over, wheel(0.0, -10.0))
            .is_empty());
        set_active(&mut world, "4");
        assert!(item
            .activate(&world.cx(fixtures::OUTPUT, None), over, wheel(0.0, 10.0))
            .is_empty());
        assert_eq!(
            item.activate(&world.cx(fixtures::OUTPUT, None), over, wheel(0.0, -10.0)),
            focus(WorkspaceRef::Number(3))
        );
    }

    #[test]
    fn a_click_focuses_the_pills_workspace_on_this_output() {
        let mut world = world();
        world
            .desk
            .workspaces
            .push(workspace("web", None, Some("web"), fixtures::OUTPUT));
        let mut item = Pills::default();
        item.desk_changed(&world);
        let cx = world.cx(fixtures::OUTPUT, None);
        let shown = pills(&world, fixtures::OUTPUT);
        assert!(item.owns(shown[2].widget()) && !item.owns(pill_widget("9")));
        assert_eq!(
            item.activate(&cx, shown[2].widget(), click()),
            focus(WorkspaceRef::Number(3))
        );
        assert_eq!(
            item.activate(&cx, shown[4].widget(), click()),
            focus(WorkspaceRef::Name("web".into()))
        );
        // Middle and right do nothing.
        for button in [MouseButton::Middle, MouseButton::Right] {
            let how = PanelActivation::Click { button, double: false };
            assert!(item.activate(&cx, shown[2].widget(), how).is_empty());
        }
        assert_eq!(
            item.tooltip(&cx, shown[1].widget()).as_deref(),
            Some("Workspace 2 · 2 windows")
        );
    }

    #[test]
    fn the_pills_follow_the_desk_and_the_config() {
        let mut world = world();
        let mut item = Pills::default();
        item.config_changed(&world);
        assert!(!item.desk_changed(&world), "nothing moved");
        world.desk.workspaces[2].active = true;
        world.desk.workspaces[1].active = false;
        assert!(item.desk_changed(&world), "another active workspace");
        // A window's change that no pill shows is not the pills' change.
        world.desk.windows[0].title = "elsewhere".into();
        assert!(!item.desk_changed(&world));

        let mut measure_cache = crate::ui::kit::measure::MeasureCache::new();
        let mut measure = TextMeasure::estimating(&mut measure_cache);
        let cx = world.cx(fixtures::OUTPUT, None);
        assert_eq!(
            item.bar_item(&cx, &mut measure),
            Some(BarItem::Fixed(24 * 3 + 34 + 4 * 3))
        );
        world.config.workspace_pills = false;
        let cx = world.cx(fixtures::OUTPUT, None);
        assert_eq!(item.bar_item(&cx, &mut measure), None, "switched off");
        assert_eq!(item.bar_item(&world.cx("NOWHERE", None), &mut measure), None);
    }

    /// Draws the pills of `world` in a 46 px bar slot at `now`, returning each pill's rect.
    fn drawn(world: &World, anim: &mut AnimState, now: Duration) -> Vec<Rect> {
        let item = Pills::default();
        let cx = world.cx(fixtures::OUTPUT, None);
        let shown = pills(world, fixtures::OUTPUT);
        let place = SlotPlace {
            rect: rect(58, 0, settled_width(&shown), 46),
            ..SlotPlace::default()
        };
        let kit = world.theme.kit();
        let state = WidgetState::default();
        let mut frame = Frame::new(Size::from((1280, 46)));
        let mut paint = BarPaint {
            frame: &mut frame,
            kit: &kit,
            state: &state,
            anim,
            now,
            vertical: false,
        };
        item.draw_bar(&cx, &place, &mut paint);
        shown
            .iter()
            .map(|pill| {
                frame
                    .prims
                    .iter()
                    .find_map(|prim| match prim {
                        crate::ui::kit::Prim::Fill { key, rect, .. } if *key == (pill.widget(), 0) => Some(*rect),
                        _ => None,
                    })
                    .expect("every pill is filled")
            })
            .collect()
    }

    #[test]
    fn the_active_width_moves_in_150_ms() {
        let mut world = world();
        let mut anim = AnimState::default();
        let start = Duration::from_secs(5);
        let widths = |rects: &[Rect]| rects.iter().map(|r| r.size.w).collect::<Vec<_>>();
        let settled = drawn(&world, &mut anim, start);
        assert_eq!(widths(&settled), [24, 34, 24, 24], "a pill appearing does not animate");
        assert_eq!(settled[0].loc.x, 58);
        assert_eq!((settled[1].loc.y, settled[1].size.h), (12, PILL_HEIGHT));
        assert!(!anim.running(start));

        // Workspace 3 becomes the active one: 2 narrows while 3 widens.
        world.desk.workspaces[1].active = false;
        world.desk.workspaces[2].active = true;
        let at = |ms| start + Duration::from_millis(ms);
        let first = drawn(&world, &mut anim, at(0));
        assert_eq!(widths(&first), [24, 34, 24, 24], "it starts from what was drawn");
        let middle = drawn(&world, &mut anim, at(40));
        assert!(anim.running(at(40)));
        let (two, three) = (middle[1].size.w, middle[2].size.w);
        assert!(24 < two && two < 34 && 24 < three && three < 34, "{middle:?}");
        for rects in [&first, &middle] {
            // The pills keep their room, 4 apart, the last one ending where it always does.
            for pair in rects.windows(2) {
                assert_eq!(pair[1].loc.x, pair[0].loc.x + pair[0].size.w + PILL_GAP, "{rects:?}");
            }
            let last = rects[3];
            assert_eq!(last.loc.x + last.size.w, 58 + 24 * 3 + 34 + 4 * 3);
        }
        let end = drawn(&world, &mut anim, at(150));
        assert_eq!(widths(&end), [24, 24, 34, 24]);
        assert!(!anim.running(at(150)), "done after 150 ms");

        // Switched again half way: it heads back from where it is, never past the room.
        world.desk.workspaces[2].active = false;
        world.desk.workspaces[0].active = true;
        drawn(&world, &mut anim, at(200));
        world.desk.workspaces[0].active = false;
        world.desk.workspaces[3].active = true;
        let mixed = drawn(&world, &mut anim, at(260));
        let last = mixed[3];
        assert_eq!(last.loc.x + last.size.w, 58 + 24 * 3 + 34 + 4 * 3, "{mixed:?}");
        assert_eq!(widths(&drawn(&world, &mut anim, at(500))), [24, 24, 24, 34]);
    }
}
