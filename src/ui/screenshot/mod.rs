//! The screenshot editor (03 §7): the interactive tool a `screenshot` bind or an IPC request
//! opens, a dialog of the modal manager like the portal's, and as modal: the keyboard and the
//! pointer are its alone while it is up, and Esc cancels it.
//!
//! It is about the whole screen rather than a card. When it shows ([`Dialog::prepare`]) the
//! screenshot tool freezes every output: each gets its *display copy*, the picture it showed,
//! drawn 1:1 on its pixels behind everything the editor draws, so the screen does not change
//! (HDR highlights included) and what is selected is what was on screen at that moment
//! ([`crate::screenshot::freeze`]). The editor dims the outputs outside the selection, draws the
//! selection's border, handles and size label ([`canvas`]), the annotations on a layer of each
//! output's own pixels ([`layer`]), and its toolbar as its card on the output that holds the
//! selection ([`toolbar`], [`Dialog::preferred_host`]). It takes every button and the wheel off
//! its card as they are ([`Dialog::raw_pointer`]).
//!
//! # The selection
//!
//! A drag selects a rectangle, a click the output under the pointer (with window snap, `W`, the
//! window under it); the handles resize it, a drag inside moves it, the arrows nudge it. It is
//! always on the export grid ([`select::snap`]): the size label shows the image's size in
//! pixels, and the file has exactly the pixels inside the border.
//!
//! # Annotations
//!
//! Pen, arrow, rectangle, ellipse and text, in the palette's colours and the widths of
//! `[screenshot]`, with undo and redo (03 §7.7). They are kept in the global layout and drawn by
//! the rasteriser the export uses, so the file shows what the editor showed.
//!
//! # Finishing
//!
//! Enter (or ✓, or a double click inside the selection) is Done: what the request or
//! `[screenshot]` says, by default save and copy. Ctrl+C copies (and saves, `copy_saves`),
//! Ctrl+S saves, Ctrl+T reads the text (and saves the image, `ocr_save`) (contract A19). The
//! answer carries the selection and the annotations ([`ScreenshotOutcome::Finish`]); the
//! screenshot tool exports them after the editor is gone
//! ([`Skarn::screenshot_ui_answered`](crate::state::Skarn::screenshot_ui_answered)). An editor a
//! program asked for over the IPC names it in the toolbar and ignores confirming actions for its
//! first [`GUARD`], so that a click meant for a window cannot confirm an editor that appeared
//! under it.

pub mod canvas;
pub mod layer;
pub mod select;
#[cfg(test)]
mod tests;
pub mod toolbar;

use std::{collections::HashMap, time::Duration};

use smithay::{
    backend::input::ButtonState,
    input::{
        keyboard::{Keysym, ModifiersState},
        pointer::CursorIcon,
    },
    output::Output,
    utils::{Logical, Physical, Point, Rectangle, Scale, Size, Transform},
};
use tracing::debug;

use self::{
    canvas::{Canvas, Shade},
    layer::AnnotationLayer,
    select::{Edges, Region},
    toolbar::{Control, Toolbar},
};
use super::{
    kit::{
        paint::{NoThumbnails, Painter},
        text_edit::{EditKey, TextEdit},
        Frame, Theme, WidgetId, WidgetState,
    },
    picker, strings, Activation, Cancel, DamagedOutputs, Dialog, Outcome, PointerSpot, Reaction, ScreenshotOutcome,
    UiKey, DOUBLE_CLICK,
};
use crate::{
    backend::render_elements::{ColorManaged, SkarnRenderElement},
    color::{ImageDescription, OutputColorState},
    decor::{Decorations, Rgba},
    render::VulkanRenderer,
    screenshot::{
        annotate::{self, Annotation, Annotations, FontSpecTemplate, Shape, TextRaster, ToPixels, Tool},
        compose::GridOutput,
        config::{ScreenshotConfig, WindowSnap},
        freeze::{FrozenView, FrozenWindow},
        FinishAction, InteractiveStart, ScreenshotId,
    },
    state::{KeyboardFocusTarget, Skarn},
};

/// How long confirming actions do nothing after an editor a program asked for appeared: the
/// screencast picker's guard.
pub const GUARD: Duration = picker::GUARD;

/// The Linux input codes of the buttons the editor uses.
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;

/// How far the wheel turns for one step of the width or the colour: a notch, as the dialogs'
/// grab reports it (logical pixels, the kit's scroll step).
const WHEEL_STEP: f64 = 45.0;

/// A pen stroke skips a point closer to the last than this, in physical pixels.
const PEN_MIN_STEP: f64 = 0.75;

/// A shape shorter than this (logical pixels) is not kept.
const MIN_SHAPE: f64 = 2.0;

/// How far around the selection the editor draws (the border, the handles, the size label),
/// logical pixels: the outputs within it are drawn again when it changes.
const SELECTION_REACH: f64 = 48.0;

/// An output as the editor saw it when it froze: what the outputs changing is measured against
/// (03 SH-25).
#[derive(Clone, Debug, PartialEq)]
pub struct OutputInfo {
    pub name: String,
    /// Its area in the global layout.
    pub area: Rectangle<i32, Logical>,
    pub scale: f64,
    pub transform: Transform,
    /// The current mode's size.
    pub mode: Size<i32, Physical>,
}

impl OutputInfo {
    /// `output`, which the space shows at `area`; `None` without a mode.
    pub fn of(output: &Output, area: Rectangle<i32, Logical>) -> Option<OutputInfo> {
        Some(OutputInfo {
            name: output.name(),
            area,
            scale: output.current_scale().fractional_scale(),
            transform: output.current_transform(),
            mode: output.current_mode()?.size,
        })
    }

    /// The output's pixels upright: what its still, its display copy and its layer are.
    pub fn size(&self) -> Size<i32, Physical> {
        self.transform.transform_size(self.mode)
    }

    fn grid(&self) -> GridOutput {
        GridOutput {
            area: self.area,
            scale: self.scale,
        }
    }
}

/// What the screenshot tool hands the editor when it shows ([`Skarn::screenshot_ui_prepare`]).
#[derive(Debug, Default)]
pub struct Prepared {
    /// Every output, in space order.
    pub outputs: Vec<OutputInfo>,
    /// The display copies, by output name (none without freeze).
    pub views: Vec<FrozenView>,
    /// The windows, front to back.
    pub windows: Vec<FrozenWindow>,
    /// The output with the focus, for `edit` on `focused-output`.
    pub focused_output: Option<String>,
    /// The focused window among `windows`, for `edit` on `focused-window`.
    pub focused_window: Option<usize>,
    /// The longest side an export may have ([`compose::export_grid`](crate::screenshot::compose)).
    pub max_side: i32,
    /// Skarn can set the clipboard: Copy works (S1.SHOT.10).
    pub clipboard: bool,
}

/// The editor's snapshot of `[screenshot]` (a reload changes nothing in an open editor).
#[derive(Clone, Debug, PartialEq)]
pub struct UiConfig {
    pub colors: Vec<Rgba>,
    pub widths: Vec<f32>,
    pub text_sizes: Vec<f32>,
    /// Text boxes' family (`text_font`, else `[decorations] font`) and weight.
    pub font: FontSpecTemplate,
    /// The dim outside the selection, 0 ..= 1.
    pub dim: f32,
    pub window_snap: WindowSnap,
}

impl UiConfig {
    /// The snapshot of `config`; `decorations_font` is `[decorations] font`, which text boxes use
    /// when `text_font` is empty.
    pub fn new(config: &ScreenshotConfig, decorations_font: &str) -> UiConfig {
        let family = [config.text_font.trim(), decorations_font.trim()]
            .into_iter()
            .find(|family| !family.is_empty())
            .map(str::to_owned);
        UiConfig {
            colors: config.colors.clone(),
            widths: config.widths.clone(),
            text_sizes: config.text_sizes.clone(),
            font: FontSpecTemplate {
                family,
                bold: config.text_bold,
            },
            dim: config.dim,
            window_snap: config.window_snap,
        }
    }
}

/// What the editor does with the pointer.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Phase {
    /// Nothing is selected.
    Idle,
    /// The left button went down at `anchor`; it is a drag once it `moved` past [`select::DRAG`].
    Selecting {
        anchor: Point<f64, Logical>,
        moved: bool,
    },
    Selected,
    /// The selection follows the pointer from `grab`, once it `moved` past [`select::DRAG`].
    Moving {
        grab: Point<f64, Logical>,
        start: Region,
        moved: bool,
    },
    /// `edges` of the selection follow the pointer from `grab`.
    Resizing {
        edges: Edges,
        grab: Point<f64, Logical>,
        start: Region,
    },
    /// A shape is being drawn (`drawing`).
    Drawing,
    /// A text box is being typed into (`text`).
    EditingText,
}

/// The text box being typed into.
#[derive(Clone, Debug, PartialEq)]
struct TextBox {
    /// The annotation it edits again; `None` for a new one.
    index: Option<usize>,
    /// Its top-left corner, global.
    at: Point<f64, Logical>,
    edit: TextEdit,
    color: Rgba,
    /// Font size, logical pixels.
    size: f32,
}

impl TextBox {
    fn annotation(&self) -> Annotation {
        Annotation {
            shape: Shape::Text {
                at: self.at,
                text: self.edit.text().to_owned(),
                size: self.size,
            },
            color: self.color,
            width: 0.0,
        }
    }
}

/// One output of the editor.
struct UiOutput {
    info: OutputInfo,
    /// Its display copy (none without freeze).
    view: Option<FrozenView>,
    /// Its annotations as pixels, made when one first touches it.
    layer: Option<AnnotationLayer>,
    /// The handles, the size label, the caret and the highlight.
    painter: Painter,
    /// The border and the dim.
    shade: Shade,
}

impl UiOutput {
    /// Global logical coordinates to its pixels.
    fn map(&self) -> ToPixels {
        ToPixels {
            origin: self.info.area.loc.to_f64(),
            scale: self.info.scale,
        }
    }
}

/// The outputs whose drawing changed.
#[derive(Debug, Default)]
struct Damage {
    all: bool,
    outputs: Vec<String>,
}

/// The screenshot editor (see the module documentation).
pub struct ScreenshotUi {
    id: ScreenshotId,
    start: InteractiveStart,
    /// The program an IPC request came from, which the toolbar names.
    requester: Option<String>,
    /// An IPC request: confirming actions wait for [`GUARD`].
    ipc: bool,
    guard_until: Option<Duration>,
    config: UiConfig,
    outputs: Vec<UiOutput>,
    /// Front to back; refreshed with the tick when the screen is not frozen.
    windows: Vec<FrozenWindow>,
    frozen: bool,
    max_side: i32,
    clipboard: bool,
    phase: Phase,
    /// Always on the export grid ([`select::snap`]).
    selection: Option<Region>,
    tool: Tool,
    color: usize,
    width: usize,
    annotations: Annotations,
    drawing: Option<Annotation>,
    /// Where the shape being drawn started (a rectangle's first corner).
    anchor: Point<f64, Logical>,
    text: Option<TextBox>,
    window_snap: bool,
    /// The window window snap would select.
    highlight: Option<usize>,
    /// Where the pointer is (global), as last seen on an output.
    pointer: Option<Point<f64, Logical>>,
    mods: ModifiersState,
    /// The last click inside the selection, for a double click.
    last_click: Option<(Point<f64, Logical>, Duration)>,
    /// The wheel's travel not yet turned into a step.
    wheel: f64,
    /// The size of text boxes as last laid out (text, size in bits), for clicking on them.
    measured: HashMap<(String, u32), Size<f64, Logical>>,
    damage: Damage,
    /// The outputs changed and the screenshot tool was told: nothing more to do.
    outputs_changed: bool,
}

impl ScreenshotUi {
    /// The editor of screenshot `id`, starting as `start` says, for `requester` (the program of an
    /// IPC request; `ipc` for any IPC request), with `config`'s palette and widths. The outputs
    /// and pictures come when it shows ([`Dialog::prepare`]).
    pub fn new(
        id: ScreenshotId,
        start: InteractiveStart,
        requester: Option<String>,
        ipc: bool,
        config: UiConfig,
    ) -> ScreenshotUi {
        let width = if config.widths.len() > 1 { 1 } else { 0 };
        ScreenshotUi {
            id,
            start,
            requester,
            ipc,
            guard_until: None,
            config,
            outputs: Vec::new(),
            windows: Vec::new(),
            frozen: false,
            max_side: crate::screenshot::MAX_EXPORT_SIDE,
            clipboard: false,
            phase: Phase::Idle,
            selection: None,
            tool: Tool::Select,
            color: 0,
            width,
            annotations: Annotations::default(),
            drawing: None,
            anchor: Point::default(),
            text: None,
            window_snap: start == InteractiveStart::Window,
            highlight: None,
            pointer: None,
            mods: ModifiersState::default(),
            last_click: None,
            wheel: 0.0,
            measured: HashMap::new(),
            damage: Damage::default(),
            outputs_changed: false,
        }
    }

    /// The editor over `prepared` without asking the compositor for it: the offscreen preview's
    /// and the tests' ([`Dialog::prepare`] does this with what the screenshot tool froze).
    pub fn with_views(
        id: ScreenshotId,
        start: InteractiveStart,
        requester: Option<String>,
        config: UiConfig,
        prepared: Prepared,
    ) -> ScreenshotUi {
        let ipc = requester.is_some();
        let mut ui = ScreenshotUi::new(id, start, requester, ipc, config);
        ui.apply(prepared);
        ui
    }

    /// Takes the outputs, pictures and windows of `prepared`, and preselects what `start` says.
    fn apply(&mut self, prepared: Prepared) {
        let Prepared {
            outputs,
            mut views,
            windows,
            focused_output,
            focused_window,
            max_side,
            clipboard,
        } = prepared;
        self.frozen = !views.is_empty();
        self.max_side = max_side;
        self.clipboard = clipboard;
        self.outputs = outputs
            .into_iter()
            .map(|info| {
                let view = views
                    .iter()
                    .position(|view| view.name == info.name)
                    .map(|index| views.swap_remove(index));
                UiOutput {
                    info,
                    view,
                    layer: None,
                    painter: Painter::new(),
                    shade: Shade::default(),
                }
            })
            .collect();
        self.windows = windows;
        let grid = self.grid();
        let selection = match self.start {
            InteractiveStart::Region => None,
            InteractiveStart::Output => focused_output
                .and_then(|name| self.outputs.iter().find(|output| output.info.name == name))
                .or_else(|| self.outputs.first())
                .map(|output| output.info.area.to_f64()),
            InteractiveStart::AllOutputs => select::bounding_box(&grid),
            InteractiveStart::Window => focused_window
                .and_then(|index| self.windows.get(index))
                .map(|window| select::window_rect(window, self.config.window_snap).to_f64()),
        };
        self.selection = selection.and_then(|selection| select::snap(selection, &grid, self.max_side));
        self.phase = if self.selection.is_some() {
            Phase::Selected
        } else {
            Phase::Idle
        };
        self.damage.all = true;
    }

    /// The outputs as the export grid sees them.
    fn grid(&self) -> Vec<GridOutput> {
        self.outputs.iter().map(|output| output.info.grid()).collect()
    }

    /// The selection (the tests').
    #[cfg(test)]
    pub fn selection(&self) -> Option<Region> {
        self.selection
    }

    /// The committed annotations (the tests').
    #[cfg(test)]
    pub fn annotations(&self) -> &[Annotation] {
        self.annotations.items()
    }

    // ---- damage -----------------------------------------------------------------------------

    /// Every output is to be drawn again.
    fn damage_all(&mut self) {
        self.damage.all = true;
    }

    /// The outputs meeting `r` (global) are to be drawn again.
    fn damage_region(&mut self, r: Region) {
        for output in &self.outputs {
            if select::clip(r, output.info.area.to_f64()).is_some() && !self.damage.outputs.contains(&output.info.name)
            {
                self.damage.outputs.push(output.info.name.clone());
            }
        }
    }

    /// What the editor draws around `selection` (the border, the handles, the label).
    fn around(selection: Region) -> Region {
        Rectangle::new(
            (selection.loc.x - SELECTION_REACH, selection.loc.y - SELECTION_REACH).into(),
            (
                selection.size.w + 2.0 * SELECTION_REACH,
                selection.size.h + 2.0 * SELECTION_REACH,
            )
                .into(),
        )
    }

    /// Sets the selection; the outputs whose dim, border or handles change are drawn again.
    fn set_selection(&mut self, selection: Option<Region>) {
        if self.selection == selection {
            return;
        }
        match (self.selection, selection) {
            (Some(old), Some(new)) => {
                self.damage_region(Self::around(old));
                self.damage_region(Self::around(new));
            }
            // The dim of every output changes.
            _ => self.damage_all(),
        }
        self.selection = selection;
    }

    /// `bounds` (global) of the annotations is to be drawn again: the layers of the outputs it
    /// meets, made where there is none yet.
    fn invalidate(&mut self, bounds: Region) {
        for output in &mut self.outputs {
            if select::clip(bounds, output.info.area.to_f64()).is_none() {
                continue;
            }
            if output.layer.is_none() {
                output.layer = AnnotationLayer::new(output.info.size());
            }
            let map = output.map();
            if let Some(layer) = &mut output.layer {
                layer.invalidate(map.rect(bounds));
            }
            if !self.damage.outputs.contains(&output.info.name) {
                self.damage.outputs.push(output.info.name.clone());
            }
        }
    }

    // ---- the model --------------------------------------------------------------------------

    /// The colour and the stroke width new shapes take.
    fn current_color(&self) -> Rgba {
        self.config
            .colors
            .get(self.color)
            .copied()
            .unwrap_or(Rgba::rgb(0xff, 0, 0))
    }

    fn current_width(&self) -> f32 {
        self.config.widths.get(self.width).copied().unwrap_or(2.0)
    }

    fn current_text_size(&self) -> f32 {
        self.config.text_sizes.get(self.width).copied().unwrap_or(24.0)
    }

    /// The scale of the output under `p` (1 off every output).
    fn scale_at(&self, p: Point<f64, Logical>) -> f64 {
        select::output_at(&self.grid(), p).map_or(1.0, |index| self.outputs[index].info.scale)
    }

    /// Whether confirming actions work at `now`: a selection exists, and an IPC request's guard
    /// has passed.
    fn armed(&self, now: Duration) -> bool {
        self.selection.is_some() && self.guard_until.map_or(true, |until| now >= until)
    }

    /// The answer for `action` at `now`, the text box being edited committed first; nothing
    /// without a selection or within the guard.
    fn confirm(&mut self, action: FinishAction, now: Duration) -> Reaction {
        if !self.armed(now) {
            debug!(
                ?action,
                "a confirming action without a selection or within the guard; ignored"
            );
            return Reaction::Ignored;
        }
        self.commit_text();
        if let Some(drawing) = self.drawing.take() {
            self.invalidate(drawing.bounds());
        }
        let Some(selection) = self.selection else {
            return Reaction::Ignored;
        };
        // OCR reads the image without annotations (SH-28), and saves it so.
        let annotations = match action {
            FinishAction::Ocr => Vec::new(),
            _ => self.annotations.items().to_vec(),
        };
        Reaction::Answer(Outcome::Screenshot(ScreenshotOutcome::Finish {
            action,
            selection,
            annotations,
        }))
    }

    /// The screenshot is not taken.
    fn cancel() -> Reaction {
        Reaction::Answer(Outcome::Screenshot(ScreenshotOutcome::Cancel(Cancel::Dismissed)))
    }

    /// Selects `r` (snapped), or nothing when it is on no output.
    fn select(&mut self, r: Option<Region>) {
        let grid = self.grid();
        let snapped = r.and_then(|r| select::snap(r, &grid, self.max_side));
        self.set_selection(snapped);
    }

    /// What a click at `p` selects: the window under it with window snap, else the output.
    fn click_target(&self, p: Point<f64, Logical>) -> Option<Region> {
        if self.window_snap {
            if let Some(index) = select::window_at(&self.windows, p, self.config.window_snap) {
                let window = select::window_rect(&self.windows[index], self.config.window_snap).to_f64();
                return select::bounding_box(&self.grid()).and_then(|bounds| select::clip(window, bounds));
            }
        }
        let grid = self.grid();
        select::output_at(&grid, p).map(|index| grid[index].area.to_f64())
    }

    /// The window-snap highlight follows the pointer (in the phases where a click selects).
    fn update_highlight(&mut self) {
        let wanted = match (self.phase, self.pointer) {
            (Phase::Idle | Phase::Selecting { moved: false, .. }, Some(p)) if self.window_snap => {
                select::window_at(&self.windows, p, self.config.window_snap)
            }
            (Phase::Selected, Some(p)) if self.window_snap && self.tool == Tool::Select => {
                let outside = self.selection.map_or(true, |selection| {
                    !select::holds(selection, p) && select::handle_at(selection, p).is_none()
                });
                outside
                    .then(|| select::window_at(&self.windows, p, self.config.window_snap))
                    .flatten()
            }
            _ => None,
        };
        if wanted != self.highlight {
            for index in [self.highlight, wanted].into_iter().flatten() {
                if let Some(window) = self.windows.get(index) {
                    let rect = select::window_rect(window, self.config.window_snap).to_f64();
                    self.damage_region(rect);
                }
            }
            self.highlight = wanted;
        }
    }

    /// The text box under `p`: the topmost text annotation whose laid-out box holds it (its
    /// estimated box when it has not been laid out yet).
    fn text_at(&self, p: Point<f64, Logical>) -> Option<usize> {
        self.annotations
            .items()
            .iter()
            .enumerate()
            .rev()
            .find_map(|(index, annotation)| {
                let Shape::Text { at, text, size } = &annotation.shape else {
                    return None;
                };
                let rect = match self.measured.get(&(text.clone(), size.to_bits())) {
                    Some(measured) => Rectangle::new(*at, *measured),
                    None => annotation.bounds(),
                };
                select::holds(rect, p).then_some(index)
            })
    }

    /// Starts typing at `p`: into the text annotation there, else into a new box.
    fn start_text(&mut self, p: Point<f64, Logical>) {
        let (index, at, text, color, size) = match self.text_at(p) {
            Some(index) => {
                let annotation = &self.annotations.items()[index];
                let Shape::Text { at, text, size } = &annotation.shape else {
                    unreachable!("text_at finds text");
                };
                (Some(index), *at, text.clone(), annotation.color, *size)
            }
            None => (None, p, String::new(), self.current_color(), self.current_text_size()),
        };
        let edit = TextEdit::new(text, annotate::MAX_TEXT_BYTES);
        let text = TextBox {
            index,
            at,
            edit,
            color,
            size,
        };
        self.invalidate(text.annotation().bounds());
        self.text = Some(text);
        self.phase = Phase::EditingText;
    }

    /// Commits the text box being edited: a new one with text is added, one edited again is
    /// changed (to nothing, if it was emptied: only undo deletes).
    fn commit_text(&mut self) {
        let Some(text) = self.text.take() else {
            return;
        };
        let annotation = text.annotation();
        self.invalidate(annotation.bounds());
        match text.index {
            Some(index) => {
                if let Some(before) = self.annotations.items().get(index) {
                    let bounds = before.bounds();
                    self.invalidate(bounds);
                }
                self.annotations.change(index, annotation);
            }
            None if !text.edit.text().trim().is_empty() => {
                self.annotations.add(annotation);
            }
            None => {}
        }
        if self.phase == Phase::EditingText {
            self.phase = self.rest_phase();
        }
    }

    /// The phase with nothing under way.
    fn rest_phase(&self) -> Phase {
        if self.selection.is_some() {
            Phase::Selected
        } else {
            Phase::Idle
        }
    }

    /// Starts drawing a shape of the current tool at `p`.
    fn start_drawing(&mut self, p: Point<f64, Logical>) {
        let shape = match self.tool {
            Tool::Pen => Shape::Pen(vec![p]),
            Tool::Arrow => Shape::Arrow { from: p, to: p },
            Tool::Rectangle => Shape::Rectangle(Rectangle::new(p, Size::default())),
            Tool::Ellipse => Shape::Ellipse(Rectangle::new(p, Size::default())),
            Tool::Select | Tool::Text => return,
        };
        self.drawing = Some(Annotation {
            shape,
            color: self.current_color(),
            width: self.current_width(),
        });
        self.anchor = p;
        self.phase = Phase::Drawing;
    }

    /// The shape being drawn follows the pointer to `p`: a pen stroke gains a point (a new
    /// stroke goes on after [`annotate::MAX_PEN_POINTS`]); the other shapes' far end is `p`, with
    /// Shift in 45° steps (arrows) or square (rectangles and ellipses).
    fn draw_to(&mut self, p: Point<f64, Logical>) {
        let scale = self.scale_at(p);
        let shift = self.mods.shift;
        let anchor = self.anchor;
        let Some(drawing) = &mut self.drawing else {
            return;
        };
        let before = drawing.bounds();
        let mut full = None;
        match &mut drawing.shape {
            Shape::Pen(points) => {
                let last = *points.last().expect("a stroke starts with a point");
                let step = ((p.x - last.x).powi(2) + (p.y - last.y).powi(2)).sqrt() * scale;
                if step < PEN_MIN_STEP {
                    return;
                }
                points.push(p);
                if points.len() >= annotate::MAX_PEN_POINTS {
                    full = Some(p);
                }
                // Only the new segment is drawn again.
                let segment = Annotation {
                    shape: Shape::Pen(vec![last, p]),
                    ..drawing.clone()
                };
                let bounds = segment.bounds();
                self.invalidate(bounds);
                if let Some(p) = full {
                    self.finish_drawing();
                    self.start_drawing(p);
                }
                return;
            }
            Shape::Arrow { from, to } => *to = if shift { constrain_angle(*from, p) } else { p },
            Shape::Rectangle(r) | Shape::Ellipse(r) => {
                let end = if shift { constrain_square(anchor, p) } else { p };
                *r = select::span(anchor, end);
            }
            Shape::Text { .. } => {}
        }
        let after = drawing.bounds();
        self.invalidate(before);
        self.invalidate(after);
    }

    /// Commits the shape being drawn, unless it is too small to be meant.
    fn finish_drawing(&mut self) {
        let Some(drawing) = self.drawing.take() else {
            return;
        };
        let bounds = drawing.bounds();
        let keep = match &drawing.shape {
            Shape::Pen(points) => points.len() >= 2,
            Shape::Arrow { from, to } => ((to.x - from.x).powi(2) + (to.y - from.y).powi(2)).sqrt() >= MIN_SHAPE,
            Shape::Rectangle(r) | Shape::Ellipse(r) => r.size.w.max(r.size.h) >= MIN_SHAPE,
            Shape::Text { .. } => false,
        };
        if keep {
            self.annotations.add(drawing);
        }
        self.invalidate(bounds);
        self.phase = self.rest_phase();
    }

    /// Drops the shape being drawn.
    fn drop_drawing(&mut self) {
        if let Some(drawing) = self.drawing.take() {
            self.invalidate(drawing.bounds());
        }
        self.phase = self.rest_phase();
    }

    fn undo(&mut self) -> Reaction {
        if self.drawing.is_some() {
            return Reaction::Ignored;
        }
        self.commit_text();
        match self.annotations.undo() {
            Some(bounds) => {
                self.invalidate(bounds);
                Reaction::Changed
            }
            None => Reaction::Ignored,
        }
    }

    fn redo(&mut self) -> Reaction {
        if self.drawing.is_some() {
            return Reaction::Ignored;
        }
        self.commit_text();
        match self.annotations.redo() {
            Some(bounds) => {
                self.invalidate(bounds);
                Reaction::Changed
            }
            None => Reaction::Ignored,
        }
    }

    /// Chooses `tool`; a text box being edited is committed when the text tool is left.
    fn set_tool(&mut self, tool: Tool) {
        if tool != Tool::Text {
            self.commit_text();
        }
        if self.drawing.is_some() {
            self.drop_drawing();
        }
        self.tool = tool;
        // The handles come and go with the selection tool.
        if let Some(selection) = self.selection {
            self.damage_region(Self::around(selection));
        }
        self.update_highlight();
    }

    /// Chooses palette entry `index`; the text box being edited takes it at once.
    fn set_color(&mut self, index: usize) {
        self.color = index.min(self.config.colors.len().saturating_sub(1));
        let color = self.current_color();
        if let Some(text) = &mut self.text {
            text.color = color;
            let bounds = text.annotation().bounds();
            self.invalidate(bounds);
        }
    }

    /// Chooses width `index`; the text box being edited takes its text size at once.
    fn set_width(&mut self, index: usize) {
        self.width = index.min(self.config.widths.len().saturating_sub(1));
        let size = self.current_text_size();
        if let Some(text) = &mut self.text {
            let before = text.annotation().bounds();
            text.size = size;
            let after = text.annotation().bounds();
            self.invalidate(before);
            self.invalidate(after);
        }
    }

    /// Steps the width (or with `color` the palette entry) by `step`, within the lists.
    fn step(&mut self, step: i32, color: bool) {
        if color {
            let last = self.config.colors.len().saturating_sub(1) as i32;
            self.set_color((self.color as i32 + step).clamp(0, last) as usize);
        } else {
            let last = self.config.widths.len().saturating_sub(1) as i32;
            self.set_width((self.width as i32 + step).clamp(0, last) as usize);
        }
    }

    /// The toolbar as the model is.
    fn toolbar(&self) -> Toolbar<'_> {
        Toolbar {
            caption: self.requester.as_deref(),
            tool: self.tool,
            colors: &self.config.colors,
            color: self.color,
            widths: &self.config.widths,
            width: self.width,
            can_undo: self.annotations.can_undo(),
            can_redo: self.annotations.can_redo(),
            clipboard: self.clipboard,
        }
    }

    /// Whether the toolbar shows: there is a selection and no drag is under way.
    fn toolbar_shown(&self) -> bool {
        self.selection.is_some() && matches!(self.phase, Phase::Selected | Phase::Drawing | Phase::EditingText)
    }

    /// The area of the output the toolbar is on.
    fn host_area(&self) -> Option<Rectangle<i32, Logical>> {
        let selection = self.selection?;
        let index = select::host_for(selection, &self.grid())?;
        Some(self.outputs[index].info.area)
    }

    // ---- input ------------------------------------------------------------------------------

    /// The left button went down at `p`.
    fn left_pressed(&mut self, p: Point<f64, Logical>) -> Reaction {
        if self.phase == Phase::EditingText {
            let inside = self
                .text
                .as_ref()
                .is_some_and(|text| select::holds(text.annotation().bounds(), p));
            if inside {
                return Reaction::Ignored;
            }
            self.commit_text();
        }
        match (self.phase, self.selection) {
            (Phase::Idle, _) | (_, None) => {
                self.phase = Phase::Selecting {
                    anchor: p,
                    moved: false,
                };
            }
            (_, Some(selection)) => match self.tool {
                Tool::Select => {
                    self.phase = if let Some(edges) = select::handle_at(selection, p) {
                        Phase::Resizing {
                            edges,
                            grab: p,
                            start: selection,
                        }
                    } else if select::holds(selection, p) {
                        Phase::Moving {
                            grab: p,
                            start: selection,
                            moved: false,
                        }
                    } else {
                        Phase::Selecting {
                            anchor: p,
                            moved: false,
                        }
                    };
                }
                Tool::Text => self.start_text(p),
                _ => self.start_drawing(p),
            },
        }
        self.update_highlight();
        Reaction::Changed
    }

    /// The left button came up at `p`, at `now`.
    fn left_released(&mut self, p: Point<f64, Logical>, now: Duration) -> Reaction {
        match self.phase {
            Phase::Selecting { moved: false, .. } => {
                let target = self.click_target(p);
                self.select(target);
                self.phase = self.rest_phase();
                self.last_click = None;
            }
            Phase::Selecting { moved: true, .. } | Phase::Resizing { .. } => {
                self.phase = self.rest_phase();
            }
            Phase::Moving { moved, .. } => {
                self.phase = self.rest_phase();
                if !moved {
                    // A click inside the selection: the second within a moment is Done.
                    let double = self.last_click.is_some_and(|(at, when)| {
                        now.saturating_sub(when) < DOUBLE_CLICK && distance(at, p) <= select::DRAG
                    });
                    if double {
                        self.last_click = None;
                        return self.confirm(FinishAction::Done, now);
                    }
                    self.last_click = Some((p, now));
                }
            }
            Phase::Drawing => self.finish_drawing(),
            Phase::Idle | Phase::Selected | Phase::EditingText => return Reaction::Ignored,
        }
        self.update_highlight();
        Reaction::Changed
    }

    /// The pointer moved to `p` (global).
    fn moved_to(&mut self, p: Point<f64, Logical>) {
        let grid = self.grid();
        match self.phase {
            Phase::Selecting { anchor, moved } => {
                let moved = moved || distance(anchor, p) > select::DRAG;
                self.phase = Phase::Selecting { anchor, moved };
                if moved {
                    let snapped = select::snap(select::span(anchor, p), &grid, self.max_side);
                    self.set_selection(snapped);
                }
            }
            Phase::Moving { grab, start, moved } => {
                let moved = moved || distance(grab, p) > select::DRAG;
                self.phase = Phase::Moving { grab, start, moved };
                if moved {
                    let Some(bounds) = select::bounding_box(&grid) else {
                        return;
                    };
                    let scale = select::export_scale(start, &grid, self.max_side);
                    let r = select::moved(start, grab, p, scale, bounds);
                    let snapped = select::snap(r, &grid, self.max_side).or(self.selection);
                    self.set_selection(snapped);
                }
            }
            Phase::Resizing { edges, grab, start } => {
                let r = select::resized(start, edges, grab, p);
                if let Some(snapped) = select::snap(r, &grid, self.max_side) {
                    self.set_selection(Some(snapped));
                }
            }
            Phase::Drawing => self.draw_to(p),
            Phase::Idle | Phase::Selected | Phase::EditingText => {}
        }
        self.update_highlight();
    }

    /// A key while a text box is being typed into; `None` when it is not the box's.
    fn text_key(&mut self, key: &UiKey, now: Duration) -> Option<Reaction> {
        self.text.as_ref()?;
        let enter = matches!(key.modified, Keysym::Return | Keysym::KP_Enter);
        if key.modified == Keysym::Escape || (enter && key.mods.ctrl) {
            self.commit_text();
            return Some(Reaction::Changed);
        }
        if key.mods.ctrl {
            // The confirming chords still work, the box committed first.
            return match key.raw_latin {
                Some(Keysym::c) => Some(self.confirm(FinishAction::Copy, now)),
                Some(Keysym::s) => Some(self.confirm(FinishAction::Save, now)),
                Some(Keysym::t) => Some(self.confirm(FinishAction::Ocr, now)),
                _ => {
                    let edit = TextEdit::key(key)?;
                    Some(self.edit_text(edit))
                }
            };
        }
        let edit = TextEdit::key(key)?;
        Some(self.edit_text(edit))
    }

    /// Applies `edit` to the text box.
    fn edit_text(&mut self, edit: EditKey) -> Reaction {
        let Some(text) = &mut self.text else {
            return Reaction::Ignored;
        };
        let before = text.annotation().bounds();
        text.edit.apply(edit);
        let after = text.annotation().bounds();
        self.invalidate(before);
        self.invalidate(after);
        // The caret moves even when the text does not change.
        Reaction::Changed
    }
}

/// The distance between two points.
fn distance(a: Point<f64, Logical>, b: Point<f64, Logical>) -> f64 {
    ((a.x - b.x).powi(2) + (a.y - b.y).powi(2)).sqrt()
}

/// `to` moved onto the nearest 45° line through `from`, at the same distance along it.
fn constrain_angle(from: Point<f64, Logical>, to: Point<f64, Logical>) -> Point<f64, Logical> {
    let (dx, dy) = (to.x - from.x, to.y - from.y);
    let length = (dx * dx + dy * dy).sqrt();
    let step = std::f64::consts::FRAC_PI_4;
    let angle = (dy.atan2(dx) / step).round() * step;
    (from.x + length * angle.cos(), from.y + length * angle.sin()).into()
}

/// `to` moved so that the rectangle from `anchor` to it is a square (the larger side kept).
fn constrain_square(anchor: Point<f64, Logical>, to: Point<f64, Logical>) -> Point<f64, Logical> {
    let (dx, dy) = (to.x - anchor.x, to.y - anchor.y);
    let side = dx.abs().max(dy.abs());
    (anchor.x + side.copysign(dx), anchor.y + side.copysign(dy)).into()
}

impl ScreenshotUi {
    /// A key, the text box's first (03 §7.3).
    fn handle_key(&mut self, key: &UiKey, state: &WidgetState, now: Duration) -> Reaction {
        self.mods = key.mods;
        if let Some(reaction) = self.text_key(key, now) {
            return reaction;
        }
        let mods = key.mods;
        match key.modified {
            // The manager moves the keyboard focus through the toolbar.
            Keysym::Tab | Keysym::ISO_Left_Tab => return Reaction::Ignored,
            Keysym::Escape => {
                return match self.phase {
                    Phase::Drawing => {
                        self.drop_drawing();
                        Reaction::Changed
                    }
                    Phase::Moving { start, .. } | Phase::Resizing { start, .. } => {
                        self.set_selection(Some(start));
                        self.phase = Phase::Selected;
                        Reaction::Changed
                    }
                    _ => Self::cancel(),
                };
            }
            Keysym::Return | Keysym::KP_Enter => {
                // With the focus ring on a toolbar button, the manager activates it.
                if state.focus_visible && state.focused.is_some() {
                    return Reaction::Ignored;
                }
                return self.confirm(FinishAction::Done, now);
            }
            _ => {}
        }
        if mods.ctrl {
            return match key.raw_latin {
                Some(Keysym::c) => self.confirm(FinishAction::Copy, now),
                Some(Keysym::s) => self.confirm(FinishAction::Save, now),
                Some(Keysym::t) => self.confirm(FinishAction::Ocr, now),
                Some(Keysym::z) if mods.shift => self.redo(),
                Some(Keysym::z) => self.undo(),
                Some(Keysym::y) => self.redo(),
                _ => Reaction::Ignored,
            };
        }
        if let Some((dx, dy)) = arrow(key.modified) {
            let grid = self.grid();
            let (Some(selection), Some(bounds)) = (self.selection, select::bounding_box(&grid)) else {
                return Reaction::Ignored;
            };
            let steps = if mods.alt { 10 } else { 1 };
            let scale = select::export_scale(selection, &grid, self.max_side);
            let r = select::nudged(selection, dx * steps, dy * steps, scale, mods.shift, bounds);
            self.select(Some(r));
            return Reaction::Changed;
        }
        if mods.alt || mods.logo {
            return Reaction::Ignored;
        }
        let tool = match key.raw_latin {
            Some(Keysym::_1 | Keysym::v) => Some(Tool::Select),
            Some(Keysym::_2 | Keysym::p) => Some(Tool::Pen),
            Some(Keysym::_3 | Keysym::a) => Some(Tool::Arrow),
            Some(Keysym::_4 | Keysym::r) => Some(Tool::Rectangle),
            Some(Keysym::_5 | Keysym::t) => Some(Tool::Text),
            Some(Keysym::_6 | Keysym::e) => Some(Tool::Ellipse),
            _ => None,
        };
        if let Some(tool) = tool {
            self.set_tool(tool);
            return Reaction::Changed;
        }
        match key.raw_latin {
            Some(Keysym::w) if matches!(self.phase, Phase::Idle | Phase::Selected) => {
                self.window_snap = !self.window_snap;
                self.update_highlight();
                Reaction::Changed
            }
            Some(Keysym::f) => {
                let grid = self.grid();
                let target = self
                    .pointer
                    .and_then(|p| select::output_at(&grid, p))
                    .map(|index| grid[index].area.to_f64());
                if target.is_none() {
                    return Reaction::Ignored;
                }
                self.select(target);
                self.phase = self.rest_phase();
                Reaction::Changed
            }
            Some(Keysym::bracketleft) => {
                self.step(-1, false);
                Reaction::Changed
            }
            Some(Keysym::bracketright) => {
                self.step(1, false);
                Reaction::Changed
            }
            _ => Reaction::Ignored,
        }
    }

    /// Lays out the committed text boxes not laid out yet, for clicking on them.
    fn measure_texts(&mut self, deco: &mut Decorations) {
        let missing: Vec<(String, f32, Rgba)> = self
            .annotations
            .items()
            .iter()
            .filter_map(|annotation| match &annotation.shape {
                Shape::Text { text, size, .. } if !self.measured.contains_key(&(text.clone(), size.to_bits())) => {
                    Some((text.clone(), *size, annotation.color))
                }
                _ => None,
            })
            .collect();
        if missing.is_empty() {
            return;
        }
        let Some(fonts) = deco.text_renderer() else {
            return;
        };
        for (text, size, color) in missing {
            let measured = fonts
                .render_block(&text, &self.config.font.spec(size), color)
                .map_or(Size::default(), |block| {
                    Size::from((f64::from(block.image.width), f64::from(block.image.height)))
                });
            self.measured.insert((text, size.to_bits()), measured);
        }
    }

    /// The caret of the text box being edited (global) and its colour: after the char it
    /// stands behind, a line high.
    fn caret(&self, deco: &mut Decorations) -> Option<(Rectangle<f64, Logical>, Rgba)> {
        let text = self.text.as_ref()?;
        let (line, _) = text.edit.caret_line();
        let caret = text.edit.caret();
        let spec = self.config.font.spec(text.size);
        let block = deco
            .text_renderer()
            .and_then(|fonts| fonts.render_block(text.edit.text(), &spec, text.color));
        let (x, height) = match &block {
            Some(block) => {
                let x = block
                    .lines
                    .get(line)
                    .and_then(|(_, stops)| stops.iter().find(|(offset, _)| *offset == caret))
                    .map_or(0.0, |(_, x)| f64::from(*x));
                (x, f64::from(block.line_height))
            }
            None => (0.0, f64::from(text.size) * 1.25),
        };
        let at = Point::from((text.at.x + x, text.at.y + height * line as f64));
        Some((Rectangle::new(at, (1.0, height).into()), text.color))
    }
}

/// The step an arrow key moves by, in export pixels.
fn arrow(keysym: Keysym) -> Option<(i32, i32)> {
    Some(match keysym {
        Keysym::Left | Keysym::KP_Left => (-1, 0),
        Keysym::Right | Keysym::KP_Right => (1, 0),
        Keysym::Up | Keysym::KP_Up => (0, -1),
        Keysym::Down | Keysym::KP_Down => (0, 1),
        _ => return None,
    })
}

impl Dialog for ScreenshotUi {
    /// The toolbar, while there is a selection and no drag is under way; nothing before.
    fn layout(&self, theme: &Theme, state: &WidgetState, host: Size<i32, Logical>) -> Frame {
        if !self.toolbar_shown() {
            return Frame::new(Size::default());
        }
        let caption = self.requester.as_deref().map(toolbar::caption);
        let toolbar = Toolbar {
            caption: caption.as_deref(),
            ..self.toolbar()
        };
        toolbar::layout(&toolbar, theme, state, host)
    }

    /// Starts the guard of an IPC request.
    fn shown(&mut self, _state: &mut WidgetState, now: Duration) {
        if self.ipc {
            self.guard_until = Some(now + GUARD);
        }
    }

    /// Starts the guard again: the user sees the editor appear now.
    fn reshown(&mut self, now: Duration) -> bool {
        if self.ipc {
            self.guard_until = Some(now + GUARD);
        }
        false
    }

    fn key(&mut self, key: &UiKey, state: &mut WidgetState, now: Duration) -> Reaction {
        self.handle_key(key, state, now)
    }

    fn modifiers_changed(&mut self, mods: &ModifiersState) -> bool {
        self.mods = *mods;
        false
    }

    fn activate(&mut self, id: WidgetId, _how: Activation, now: Duration) -> Reaction {
        let Some(control) = toolbar::control(&self.toolbar(), id) else {
            return Reaction::Ignored;
        };
        match control {
            Control::Tool(tool) => self.set_tool(tool),
            Control::Color(index) => self.set_color(index),
            Control::Width(index) => self.set_width(index),
            Control::Undo => return self.undo(),
            Control::Redo => return self.redo(),
            Control::Ocr => return self.confirm(FinishAction::Ocr, now),
            Control::Copy => return self.confirm(FinishAction::Copy, now),
            Control::Save => return self.confirm(FinishAction::Save, now),
            Control::Done => return self.confirm(FinishAction::Done, now),
            Control::Cancel => return Self::cancel(),
        }
        Reaction::Changed
    }

    /// Follows the compositor: outputs changing cancel the editor (SH-25), and without freeze
    /// the window snap follows the windows.
    fn refresh(&mut self, skarn: &mut Skarn) -> bool {
        // The hooks see outputs come and go; this sees modes, scales, transforms and positions
        // change. The screenshot tool closes the editor once it is back in the manager (the
        // tick holds it out of the manager while it refreshes).
        if !self.outputs.is_empty() && !self.outputs_changed {
            let now: Vec<OutputInfo> = skarn
                .space
                .outputs()
                .filter_map(|output| OutputInfo::of(output, skarn.space.output_geometry(output)?))
                .collect();
            if !same_outputs(&now, self.outputs.iter().map(|output| &output.info)) {
                self.outputs_changed = true;
                debug!(id = self.id.0, "the outputs changed under the screenshot editor");
                skarn.handle.insert_idle(|state| state.screenshot_outputs_changed());
            }
        }
        if !self.frozen && !self.outputs.is_empty() {
            let windows = skarn.frozen_windows();
            if windows != self.windows {
                self.windows = windows;
                self.highlight = None;
                self.update_highlight();
            }
        }
        false
    }

    /// Gives back the colour holds, the display copies and the layers.
    fn closed(&mut self, skarn: &mut Skarn) {
        skarn.screenshot_ui_closed(self.id);
        self.outputs.clear();
    }

    /// Where the toolbar goes: under, over or inside the selection (03 §7.5).
    fn card_origin(&self, host: Size<i32, Logical>, card: Size<i32, Logical>) -> Point<i32, Logical> {
        match (self.selection, self.host_area()) {
            (Some(selection), Some(area)) => {
                let local = Rectangle::new(selection.loc - area.loc.to_f64(), selection.size);
                toolbar::origin(host, card, local)
            }
            _ => super::card_origin(host, card),
        }
    }

    /// The editor dims what it wants dimmed itself.
    fn scrim(&self) -> bool {
        false
    }

    /// The pointer moved: a drag goes on, a shape grows, the highlight follows. What that
    /// changes is reported through [`Dialog::take_damage`].
    fn pointer_moved(&mut self, spot: Option<&PointerSpot>) -> bool {
        let Some(spot) = spot else {
            return false;
        };
        self.pointer = Some(spot.global);
        self.moved_to(spot.global);
        false
    }

    /// Freezes the outputs ([`Skarn::screenshot_ui_prepare`]) and preselects what the request
    /// asked for.
    fn prepare(&mut self, skarn: &mut Skarn) -> Result<(), Cancel> {
        let mut prepared = skarn.screenshot_ui_prepare(self.id)?;
        // The focused window is the one the dialogs took the keyboard from.
        if self.start == InteractiveStart::Window {
            let focus = skarn.ui.restore.target(|focus| skarn.ui_focus_shown(focus));
            if let Some(KeyboardFocusTarget::Window(window)) = focus {
                let client = skarn.space.element_geometry(&window);
                prepared.focused_window = prepared.windows.iter().position(|w| Some(w.client) == client);
            }
        }
        self.apply(prepared);
        Ok(())
    }

    fn raw_pointer(&self) -> bool {
        true
    }

    fn pointer_button(
        &mut self,
        button: u32,
        state: ButtonState,
        spot: Option<&PointerSpot>,
        mods: &ModifiersState,
        now: Duration,
    ) -> Reaction {
        self.mods = *mods;
        if let Some(spot) = spot {
            self.pointer = Some(spot.global);
        }
        let Some(p) = self.pointer else {
            return Reaction::Ignored;
        };
        match (button, state) {
            (BTN_LEFT, ButtonState::Pressed) => self.left_pressed(p),
            (BTN_LEFT, ButtonState::Released) => self.left_released(p, now),
            (BTN_RIGHT, ButtonState::Pressed) if self.phase == Phase::Drawing => {
                self.drop_drawing();
                Reaction::Changed
            }
            _ => Reaction::Ignored,
        }
    }

    /// The wheel with a drawing tool: the width, or with Shift the colour; up is more.
    fn pointer_axis(&mut self, delta: f64, _spot: Option<&PointerSpot>, mods: &ModifiersState) -> Reaction {
        if self.tool == Tool::Select {
            return Reaction::Ignored;
        }
        self.wheel += delta;
        let mut changed = false;
        while self.wheel.abs() >= WHEEL_STEP {
            let down = self.wheel > 0.0;
            self.wheel -= WHEEL_STEP.copysign(self.wheel);
            self.step(if down { -1 } else { 1 }, mods.shift);
            changed = true;
        }
        if changed {
            Reaction::Changed
        } else {
            Reaction::Ignored
        }
    }

    /// The output holding the selection's bottom centre (03 §7.5).
    fn preferred_host(&self) -> Option<String> {
        let selection = self.selection?;
        let index = select::host_for(selection, &self.grid())?;
        Some(self.outputs[index].info.name.clone())
    }

    fn cursor_at(&self, spot: Option<&PointerSpot>) -> Option<CursorIcon> {
        let p = spot.map(|spot| spot.global).or(self.pointer);
        Some(match self.phase {
            Phase::Moving { .. } => CursorIcon::Move,
            Phase::Resizing { edges, .. } => select::cursor(edges),
            Phase::Drawing | Phase::Selecting { .. } | Phase::Idle => CursorIcon::Crosshair,
            Phase::EditingText => CursorIcon::Text,
            Phase::Selected => match (self.tool, self.selection, p) {
                (Tool::Text, ..) => CursorIcon::Text,
                (Tool::Select, Some(selection), Some(p)) => match select::handle_at(selection, p) {
                    Some(edges) => select::cursor(edges),
                    None if select::holds(selection, p) => CursorIcon::Move,
                    None => CursorIcon::Crosshair,
                },
                _ => CursorIcon::Crosshair,
            },
        })
    }

    fn take_damage(&mut self) -> DamagedOutputs {
        let damage = std::mem::take(&mut self.damage);
        if damage.all {
            DamagedOutputs::All
        } else if damage.outputs.is_empty() {
            DamagedOutputs::None
        } else {
            DamagedOutputs::Outputs(damage.outputs)
        }
    }

    /// On `output`, front to back: the caret, the size label, the handles, the highlight, the
    /// border, the dim, the annotation layer and the frozen picture (03 §7.6).
    fn output_elements(
        &mut self,
        output: &Output,
        renderer: &mut VulkanRenderer,
        deco: &mut Decorations,
        scale: Scale<f64>,
        output_color: &OutputColorState,
    ) -> Vec<SkarnRenderElement> {
        let name = output.name();
        let Some(index) = self.outputs.iter().position(|ui| ui.info.name == name) else {
            return Vec::new();
        };
        self.measure_texts(deco);
        let caret = self.caret(deco);
        let theme = Theme::new(deco.config(), deco.generation());
        let grid = self.grid();
        let label = self
            .selection
            .and_then(|selection| select::export_size(selection, &grid, self.max_side))
            .map(|size| strings::screenshot_size(size.w, size.h));
        let handles = self.tool == Tool::Select && !matches!(self.phase, Phase::Drawing | Phase::EditingText);
        let highlight = self
            .highlight
            .and_then(|index| self.windows.get(index))
            .map(|window| select::window_rect(window, self.config.window_snap));
        let ui = &mut self.outputs[index];
        let canvas = Canvas {
            area: ui.info.area,
            selection: self.selection,
            handles,
            highlight,
            label,
            caret,
        };
        let frame = canvas::frame(&canvas, &theme);
        let mut elements = ui.painter.elements(
            &frame,
            (0, 0).into(),
            scale,
            renderer,
            deco,
            &NoThumbnails,
            output_color,
        );
        let selection = self
            .selection
            .map(|selection| canvas::physical_selection(selection, ui.info.area.loc, ui.info.scale));
        elements.extend(
            ui.shade
                .elements(ui.info.size(), ui.info.scale, selection, self.config.dim, output_color),
        );
        if let Some(layer) = &mut ui.layer {
            let map = ui_map(&ui.info);
            // The annotation a text box edits again shows as the box.
            let editing = self.text.as_ref().and_then(|text| text.index);
            let kept: Vec<Annotation>;
            let items = match editing {
                Some(skip) => {
                    kept = (self.annotations.items().iter().enumerate())
                        .filter(|(index, _)| *index != skip)
                        .map(|(_, annotation)| annotation.clone())
                        .collect();
                    &kept[..]
                }
                None => self.annotations.items(),
            };
            let extra = self
                .drawing
                .clone()
                .or_else(|| self.text.as_ref().map(TextBox::annotation));
            let mut none = annotate::NoText;
            let fonts: &mut dyn TextRaster = match deco.text_renderer() {
                Some(fonts) => fonts,
                None => &mut none,
            };
            if let Some(element) = layer.element(renderer, items, extra.as_ref(), map, fonts, &self.config.font) {
                elements.push(SkarnRenderElement::Physical(ColorManaged::new(
                    element,
                    ImageDescription::SDR_SRGB,
                    output_color,
                )));
            }
        }
        if let Some(view) = &ui.view {
            elements.push(canvas::frozen_picture(view, renderer, output_color));
        }
        elements
    }
}

/// Global logical coordinates to the pixels of the output `info` describes.
fn ui_map(info: &OutputInfo) -> ToPixels {
    ToPixels {
        origin: info.area.loc.to_f64(),
        scale: info.scale,
    }
}

/// Whether the outputs now are those the editor froze, in the same order.
fn same_outputs<'a>(now: &[OutputInfo], before: impl ExactSizeIterator<Item = &'a OutputInfo>) -> bool {
    now.len() == before.len() && now.iter().zip(before).all(|(a, b)| a == b)
}
