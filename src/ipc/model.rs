//! Building the IPC's objects (`skarn_ipc::model`, 02 §7) from what Skarn knows.
//!
//! [`crate::ipc::host`] gathers the facts from the compositor's state (the space, the toplevel
//! list, the workspaces, the clients); the functions here turn them into wire objects. They are
//! pure, so the rules the wire promises are tested without a compositor:
//!
//! * a window's `frame` is Skarn's frame around its client area, and equals `geometry` when
//!   Skarn draws none (a fullscreen window, [`FrameInsets`]);
//! * a window's `output` is the output its centre is on while it is shown, else the one it
//!   overlaps most, else its workspace's ([`window_output`]);
//! * titles and app ids are clipped exactly as the toplevel lists clip them (contract A13);
//! * the active window (02 I14) is the window with the keyboard focus, or the last one that had
//!   it while a layer surface, a menu or one of Skarn's dialogs holds the keyboard
//!   ([`ActiveWindow`]); it is settled once per loop turn, so a focus that bounces within a turn
//!   changes nothing;
//! * lists come in the orders 02 §8.2 states ([`sort_workspaces`], [`sort_outputs`]).

use skarn_ipc::{
    model::{
        BlurSource, DecorationMode, Effects, Focus, KeyboardHolder, PidSource, Rect, SandboxInfo, Size, Window,
        WindowIcon, Workspace, X11Info,
    },
    LayerId, OutputName, WindowId, WorkspaceId,
};
use smithay::utils::{Logical, Rectangle, Transform};

use crate::{capture::toplevels::clip, decor::FrameLayout, effects::BlurMode, workspace::WorkspaceInfo};

/// A rectangle of the global layout on the wire.
pub fn rect(rect: Rectangle<i32, Logical>) -> Rect {
    Rect {
        x: rect.loc.x,
        y: rect.loc.y,
        width: rect.size.w,
        height: rect.size.h,
    }
}

/// How far Skarn's frame reaches past a window's client area on each side: the titlebar and
/// the border (never the invisible resize band, which is not part of the frame).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameInsets {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl FrameInsets {
    /// The insets of a frame laid out as `layout` (see [`crate::decor::frame_layout_for`], which
    /// has none for a fullscreen window).
    pub fn of(layout: &FrameLayout) -> FrameInsets {
        let client = layout.client;
        FrameInsets {
            left: client.loc.x,
            top: client.loc.y,
            right: layout.size.w - client.loc.x - client.size.w,
            bottom: layout.size.h - client.loc.y - client.size.h,
        }
    }

    /// The frame around the client area `geometry`.
    pub fn around(&self, geometry: Rect) -> Rect {
        Rect {
            x: geometry.x - self.left,
            y: geometry.y - self.top,
            width: geometry.width + self.left + self.right,
            height: geometry.height + self.top + self.bottom,
        }
    }
}

/// An output of the layout, for [`window_output`].
#[derive(Clone, Debug, PartialEq)]
pub struct OutputArea {
    pub name: OutputName,
    pub area: Rect,
}

/// Whether `point` lies in `rect` (right and bottom edges excluded, as Smithay's `contains`).
fn contains(rect: &Rect, (x, y): (i32, i32)) -> bool {
    x >= rect.x && y >= rect.y && x < rect.x + rect.width && y < rect.y + rect.height
}

/// The area two rectangles share.
fn overlap(a: &Rect, b: &Rect) -> i64 {
    let width = (a.x + a.width).min(b.x + b.width) - a.x.max(b.x);
    let height = (a.y + a.height).min(b.y + b.height) - a.y.max(b.y);
    if width <= 0 || height <= 0 {
        0
    } else {
        i64::from(width) * i64::from(height)
    }
}

/// The output a window is on (02 §7.1 `output`). A shown window is on the output holding the
/// centre of its `geometry`, else (its centre in a gap between outputs of different sizes) the
/// one it overlaps most: the one where the user sees it, which is also what the workspaces take
/// for its output (`Skarn::window_placement`). A window that is not shown (minimized, on a hidden
/// workspace) is on its workspace's output; without one (before the workspaces place windows),
/// on the output its return geometry would put it on. `None` when it is on no output.
pub fn window_output(
    visible: bool,
    geometry: Rect,
    workspace_output: Option<&str>,
    outputs: &[OutputArea],
) -> Option<OutputName> {
    if !visible {
        if let Some(name) = workspace_output {
            return Some(name.to_owned());
        }
    }
    let centre = (geometry.x + geometry.width / 2, geometry.y + geometry.height / 2);
    outputs
        .iter()
        .find(|output| contains(&output.area, centre))
        .or_else(|| {
            outputs
                .iter()
                .map(|output| (overlap(&output.area, &geometry), output))
                .filter(|(shared, _)| *shared > 0)
                // The first of equals, so the answer does not flip between them.
                .fold(None::<(i64, &OutputArea)>, |best, (shared, output)| match best {
                    Some((most, _)) if most >= shared => best,
                    _ => Some((shared, output)),
                })
                .map(|(_, output)| output)
        })
        .map(|output| output.name.clone())
        .or_else(|| workspace_output.map(str::to_owned))
}

/// Everything a window object is made of, as [`crate::ipc::host`] gathers it.
#[derive(Clone, Debug, Default)]
pub struct WindowInput {
    pub id: WindowId,
    /// The toplevel list's `listing_serial` (contract A12).
    pub created_seq: u64,
    pub title: String,
    pub app_id: String,
    /// The title and app id it was listed with; `None`: the current ones.
    pub initial: Option<(String, String)>,
    pub pid: Option<u32>,
    pub pid_source: Option<PidSource>,
    pub program: Option<String>,
    pub x11: Option<X11Info>,
    pub sandbox: Option<SandboxInfo>,
    pub workspace: Option<WorkspaceId>,
    /// The output of its workspace.
    pub workspace_output: Option<OutputName>,
    /// Its client area; for a window that is not shown, where it returns to.
    pub geometry: Rect,
    /// Skarn's frame around it; `None` without one (fullscreen, override-redirect, not drawn).
    pub frame: Option<FrameInsets>,
    /// Skarn draws its titlebar.
    pub server_decorated: bool,
    pub min_size: Size,
    pub max_size: Size,
    pub stack: Option<u32>,
    /// It is the active window.
    pub active: bool,
    /// [`crate::window::focus_stamp`]: 0 = never active.
    pub focus_seq: u64,
    pub last_focused_ms: Option<u64>,
    pub minimized: bool,
    pub maximized: bool,
    pub fullscreen: bool,
    pub urgent: bool,
    /// Mapped in the space.
    pub visible: bool,
    pub transient_for: Option<WindowId>,
    pub modal: bool,
    pub idle_inhibiting: bool,
    pub captured: bool,
    pub no_screencast: bool,
    pub always_on_top: bool,
    pub pinned: bool,
    pub tags: Vec<String>,
    pub icon: WindowIcon,
    pub effects: Effects,
}

/// The `effects` object of a window or a layer surface (EFX contract §8.1).
///
/// `opacity` is the value the surface is drawn with now, rounded to four decimals so the wire does
/// not carry `f32` noise (`0.92` not `0.9200000166893005`). `mode` is what the rules and the IPC
/// override made of the blur: only `on` names a source Skarn knows by itself (`ipc` when
/// `set-window-blur` set it, else a rule); `client` and the default both blur only while the client
/// has a request that policy lets through (`client_blur`), and `off` blurs nothing.
pub fn effects(opacity: f32, mode: BlurMode, ipc_blur: bool, client_blur: bool, rules: Vec<u32>) -> Effects {
    let blur = match mode {
        BlurMode::On if ipc_blur => BlurSource::Ipc,
        BlurMode::On => BlurSource::Rule,
        BlurMode::Client | BlurMode::Default if client_blur => BlurSource::Client,
        BlurMode::Client | BlurMode::Default | BlurMode::Off => BlurSource::Off,
    };
    Effects {
        opacity: (f64::from(opacity) * 1e4).round() / 1e4,
        blur,
        rules,
    }
}

/// The window object of `input`, on the outputs `outputs`.
pub fn window(input: WindowInput, outputs: &[OutputArea]) -> Window {
    let output = window_output(
        input.visible,
        input.geometry,
        input.workspace_output.as_deref(),
        outputs,
    );
    let frame = match input.frame {
        Some(insets) => insets.around(input.geometry),
        None => input.geometry,
    };
    let (initial_title, initial_app_id) = input
        .initial
        .unwrap_or_else(|| (input.title.clone(), input.app_id.clone()));
    Window {
        id: input.id,
        created_seq: input.created_seq,
        title: clip(input.title),
        app_id: clip(input.app_id),
        initial_title: clip(initial_title),
        initial_app_id: clip(initial_app_id),
        pid: input.pid,
        pid_source: input.pid.and(input.pid_source),
        program: input.program,
        xwayland: input.x11.is_some(),
        x11: input.x11,
        sandbox: input.sandbox,
        workspace: input.workspace,
        output,
        geometry: input.geometry,
        frame,
        min_size: input.min_size,
        max_size: input.max_size,
        stack: input.stack,
        focused: input.active,
        focus_seq: input.focus_seq,
        last_focused_ms: input.last_focused_ms,
        minimized: input.minimized,
        maximized: input.maximized,
        fullscreen: input.fullscreen,
        urgent: input.urgent,
        visible: input.visible,
        floating: true,
        decorations: if input.server_decorated {
            DecorationMode::Server
        } else {
            DecorationMode::Client
        },
        transient_for: input.transient_for,
        modal: input.modal,
        idle_inhibiting: input.idle_inhibiting,
        captured: input.captured,
        no_screencast: input.no_screencast,
        always_on_top: input.always_on_top,
        pinned: input.pinned,
        tags: input.tags,
        icon: input.icon,
        effects: input.effects,
    }
}

/// What the keyboard focus is on, as the active window sees it.
#[derive(Clone, Debug, PartialEq)]
pub enum Focused<W> {
    /// A window, or a menu of one (a popup whose root is the window).
    Window(W),
    /// Something that is not a window: a layer surface or one of its menus.
    Other,
    /// Nothing.
    Nothing,
}

/// The active window (02 I14): the window holding the keyboard focus, or the last one that
/// held it while something else (a layer surface such as a launcher, one of Skarn's dialogs,
/// the lock screen) holds the keyboard. Nothing is the active window only after the focus was
/// cleared (a click on the empty desktop, the last window gone) or the active window closed.
///
/// The focus is followed as it moves ([`ActiveWindow::focus_changed`]), but a change counts once
/// per loop turn ([`ActiveWindow::settle`]): a focus that goes from a window to another and back
/// within one turn (a dialog client mapping and unmapping, a refocus after a restack) is no
/// change for the IPC.
#[derive(Clone, Debug)]
pub struct ActiveWindow<W> {
    current: Option<W>,
    /// What the last [`ActiveWindow::settle`] saw.
    settled: Option<W>,
}

impl<W> Default for ActiveWindow<W> {
    fn default() -> Self {
        ActiveWindow {
            current: None,
            settled: None,
        }
    }
}

impl<W: Clone + PartialEq> ActiveWindow<W> {
    /// The active window.
    pub fn get(&self) -> Option<&W> {
        self.current.as_ref()
    }

    /// The keyboard focus moved to `focus`.
    pub fn focus_changed(&mut self, focus: Focused<W>) {
        match focus {
            Focused::Window(window) => self.current = Some(window),
            Focused::Other => {}
            Focused::Nothing => self.current = None,
        }
    }

    /// `window` closed: it is no longer the active window, whatever holds the keyboard.
    pub fn window_closed(&mut self, window: &W) {
        if self.current.as_ref() == Some(window) {
            self.current = None;
        }
    }

    /// Ends a loop turn: whether the active window is another than at the end of the last turn.
    pub fn settle(&mut self) -> bool {
        if self.settled == self.current {
            return false;
        }
        self.settled = self.current.clone();
        true
    }
}

/// Who holds the keyboard, for [`focus`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Holder {
    /// A window or one of its menus.
    Window,
    /// A layer surface (or one of its menus), with its id.
    Layer(LayerId),
    /// Nothing.
    Nothing,
}

/// The focus object (02 §7.4). One of Skarn's dialogs holds the keyboard over anything else it
/// took it from; the lock screen over the clients.
pub fn focus(
    window: Option<WindowId>,
    output: Option<OutputName>,
    workspace: Option<WorkspaceId>,
    dialog: bool,
    locked: bool,
    holder: Holder,
) -> Focus {
    let (keyboard, layer) = if dialog {
        (KeyboardHolder::Dialog, None)
    } else if locked {
        (KeyboardHolder::Lock, None)
    } else {
        match holder {
            Holder::Window => (KeyboardHolder::Window, None),
            Holder::Layer(id) => (KeyboardHolder::Layer, Some(id)),
            Holder::Nothing => (KeyboardHolder::None, None),
        }
    };
    Focus {
        window,
        output,
        workspace,
        keyboard,
        layer,
    }
}

/// The workspace object of `info` (02 §7.2). `home` is its configured home output; `window_id`
/// names a window on the wire (a window that is not listed has no id).
pub fn workspace<W>(
    info: &WorkspaceInfo<W>,
    home: Option<String>,
    window_id: impl Fn(&W) -> Option<WindowId>,
) -> Workspace {
    let label = match (&info.name, info.number) {
        (Some(name), _) => name.clone(),
        (None, Some(number)) => number.to_string(),
        (None, None) => info.reference.clone(),
    };
    Workspace {
        id: info.reference.clone(),
        number: info.number,
        name: info.name.clone(),
        label,
        special: info.special,
        output: info.output.clone(),
        home_output: home,
        active: info.active,
        focused: info.focused,
        urgent: info.urgent,
        persistent: info.persistent,
        windows: u32::try_from(info.windows).unwrap_or(u32::MAX),
        has_fullscreen: info.fullscreen,
        last_window: info.last_focus.as_ref().and_then(window_id),
    }
}

/// Workspaces in the order of the `workspaces` query: numbered ones by number, then special
/// ones by name.
pub fn sort_workspaces(workspaces: &mut [Workspace]) {
    workspaces.sort_by(|a, b| {
        let key = |ws: &Workspace| (ws.special, ws.number.unwrap_or(0), ws.name.clone().unwrap_or_default());
        key(a).cmp(&key(b))
    });
}

/// A transform as `[outputs] transform` spells it.
pub fn transform_name(transform: Transform) -> &'static str {
    match transform {
        Transform::Normal => "normal",
        Transform::_90 => "90",
        Transform::_180 => "180",
        Transform::_270 => "270",
        Transform::Flipped => "flipped",
        Transform::Flipped90 => "flipped-90",
        Transform::Flipped180 => "flipped-180",
        Transform::Flipped270 => "flipped-270",
    }
}

/// Outputs in the order of the `outputs` query: by position, left to right, then top to bottom.
pub fn sort_outputs(outputs: &mut [skarn_ipc::model::Output]) {
    outputs.sort_by_key(|output| (output.logical.x, output.logical.y, output.name.clone()));
}

#[cfg(test)]
mod tests {
    use smithay::utils::Size as SmithaySize;

    use super::*;
    use crate::{decor::DecorationsConfig, window::WindowFacts, workspace::WorkspaceId as ModelWorkspaceId};

    fn area(name: &str, x: i32, y: i32, width: i32, height: i32) -> OutputArea {
        OutputArea {
            name: name.into(),
            area: Rect { x, y, width, height },
        }
    }

    fn at(x: i32, y: i32, width: i32, height: i32) -> Rect {
        Rect { x, y, width, height }
    }

    #[test]
    fn effects_name_where_the_blur_comes_from() {
        // A rule's `on` is `rule`, the IPC's `ipc`; `off` blurs nothing whatever the client asks.
        assert_eq!(effects(1.0, BlurMode::On, false, false, vec![]).blur, BlurSource::Rule);
        assert_eq!(effects(1.0, BlurMode::On, true, true, vec![]).blur, BlurSource::Ipc);
        assert_eq!(effects(1.0, BlurMode::Off, false, true, vec![]).blur, BlurSource::Off);
        // `client` and no opinion blur only while the client's request stands.
        for mode in [BlurMode::Client, BlurMode::Default] {
            assert_eq!(effects(1.0, mode, false, false, vec![]).blur, BlurSource::Off);
            assert_eq!(effects(1.0, mode, false, true, vec![]).blur, BlurSource::Client);
        }
        // The opacity is the f32 the renderer reads, without its noise.
        let shown = effects(0.92, BlurMode::Default, false, false, vec![1, 3]);
        assert_eq!((shown.opacity, shown.rules), (0.92, vec![1, 3]));
        assert_eq!(serde_json::to_string(&shown.opacity).unwrap(), "0.92");
    }

    /// A shown window at `geometry`.
    fn input(id: &str, geometry: Rect) -> WindowInput {
        WindowInput {
            id: id.into(),
            geometry,
            visible: true,
            ..WindowInput::default()
        }
    }

    fn decorations() -> DecorationsConfig {
        DecorationsConfig {
            titlebar_height: 30,
            border_width: 2,
            resize_handle_width: 8,
            ..DecorationsConfig::default()
        }
    }

    #[test]
    fn frame_and_geometry() {
        let config = decorations();
        let geometry = at(100, 200, 800, 600);
        let size = SmithaySize::from((800, 600));

        // Skarn's titlebar and border: the frame reaches 2 px past each side and 30 px more
        // above; the invisible resize band is not part of it.
        let layout = FrameLayout::new(&config, size, false, true);
        let server = window(
            WindowInput {
                frame: Some(FrameInsets::of(&layout)),
                server_decorated: true,
                ..input("a", geometry)
            },
            &[],
        );
        assert_eq!(server.geometry, geometry);
        assert_eq!(server.frame, at(98, 168, 804, 634));
        assert_eq!(server.decorations, DecorationMode::Server);
        // The frame Skarn draws (`Skarn::window_frame`) is the same rectangle.
        let drawn = crate::decor::frame_rect(&config, Rectangle::new((100, 200).into(), size), false);
        assert_eq!(server.frame, rect(drawn));

        // A window that draws its own titlebar keeps Skarn's border only.
        let layout = FrameLayout::new(&config, size, false, false);
        let client = window(
            WindowInput {
                frame: Some(FrameInsets::of(&layout)),
                ..input("b", geometry)
            },
            &[],
        );
        assert_eq!(client.frame, at(98, 198, 804, 604));
        assert_eq!(client.decorations, DecorationMode::Client);

        // A maximized decorated window has a titlebar and no border.
        let layout = FrameLayout::new(&config, size, true, true);
        assert_eq!(FrameInsets::of(&layout).around(geometry), at(100, 170, 800, 630));

        // A fullscreen window has no frame (`frame_layout_for` answers none): the frame is its
        // geometry, whoever would decorate it otherwise.
        let fullscreen = window(
            WindowInput {
                fullscreen: true,
                server_decorated: true,
                ..input("c", at(0, 0, 1920, 1080))
            },
            &[],
        );
        assert_eq!(fullscreen.frame, fullscreen.geometry);
        assert!(fullscreen.fullscreen && fullscreen.floating);
    }

    #[test]
    fn the_output_of_a_window_across_two_outputs() {
        let outputs = [area("DP-1", 0, 0, 1920, 1080), area("DP-2", 1920, 0, 2560, 1440)];
        let output = |geometry: Rect, visible: bool, workspace: Option<&str>| {
            window(
                WindowInput {
                    visible,
                    workspace_output: workspace.map(str::to_owned),
                    ..input("a", geometry)
                },
                &outputs,
            )
            .output
        };
        // Mostly on DP-1, centre on DP-1.
        assert_eq!(output(at(1000, 100, 1000, 500), true, None).as_deref(), Some("DP-1"));
        // The centre crossed over: DP-2, though its workspace may still say DP-1.
        assert_eq!(
            output(at(1500, 100, 1000, 500), true, Some("DP-1")).as_deref(),
            Some("DP-2")
        );
        // The centre is below DP-1 (DP-2 is taller): the output it overlaps most.
        assert_eq!(output(at(1400, 1000, 1000, 400), true, None).as_deref(), Some("DP-2"));
        assert_eq!(output(at(100, 900, 1000, 400), true, None).as_deref(), Some("DP-1"));
        // Off every output.
        assert_eq!(output(at(5000, 5000, 100, 100), true, None), None);
        // Not shown: its workspace's output wins over where it would return to.
        assert_eq!(
            output(at(1500, 100, 1000, 500), false, Some("DP-1")).as_deref(),
            Some("DP-1")
        );
        // Not shown and no workspace (before WM.4 places windows): where it returns to.
        assert_eq!(output(at(3000, 100, 400, 300), false, None).as_deref(), Some("DP-2"));
    }

    #[test]
    fn titles_and_app_ids_are_clipped_like_the_lists() {
        let long = "é".repeat(700); // 1400 bytes
        let window = window(
            WindowInput {
                title: long.clone(),
                app_id: "org.example".into(),
                ..input("a", at(0, 0, 10, 10))
            },
            &[],
        );
        assert_eq!(window.title, clip(long.clone()));
        assert_eq!(window.title.len(), 1024);
        assert_eq!(
            window.initial_title, window.title,
            "without a listing, the current title"
        );
        assert_eq!(window.app_id, "org.example");

        let listed = self::window(
            WindowInput {
                initial: Some(("Loading".into(), "org.example".into())),
                title: long,
                ..input("a", at(0, 0, 10, 10))
            },
            &[],
        );
        assert_eq!(listed.initial_title, "Loading");
    }

    #[test]
    fn a_layer_holding_the_keyboard_keeps_the_active_window() {
        let mut active = ActiveWindow::default();
        active.focus_changed(Focused::Window("editor"));
        assert!(active.settle());
        assert_eq!(active.get(), Some(&"editor"));

        // A launcher takes the keyboard, then a dialog of Skarn (which clears the focus without
        // telling the seat handler, so nothing is reported for it).
        active.focus_changed(Focused::Other);
        assert!(!active.settle());
        assert_eq!(active.get(), Some(&"editor"));
        let holder = focus(
            active.get().map(|id| id.to_string()),
            None,
            None,
            false,
            false,
            Holder::Layer(7),
        );
        assert_eq!((holder.keyboard, holder.layer), (KeyboardHolder::Layer, Some(7)));
        assert_eq!(holder.window.as_deref(), Some("editor"));
        let dialog = focus(Some("editor".into()), None, None, true, false, Holder::Nothing);
        assert_eq!((dialog.keyboard, dialog.layer), (KeyboardHolder::Dialog, None));
        let locked = focus(Some("editor".into()), None, None, false, true, Holder::Nothing);
        assert_eq!(locked.keyboard, KeyboardHolder::Lock);

        // The launcher goes, the focus returns to the window: no change either.
        active.focus_changed(Focused::Window("editor"));
        assert!(!active.settle());

        // A click on the empty desktop clears it; so does closing the active window.
        active.focus_changed(Focused::Nothing);
        assert!(active.settle());
        assert_eq!(active.get(), None);
        active.focus_changed(Focused::Window("terminal"));
        active.focus_changed(Focused::Other);
        active.window_closed(&"editor");
        assert_eq!(
            active.get(),
            Some(&"terminal"),
            "another window closing changes nothing"
        );
        active.window_closed(&"terminal");
        assert_eq!(active.get(), None);
    }

    #[test]
    fn a_focus_bounce_within_one_turn_changes_nothing() {
        let mut active = ActiveWindow::default();
        active.focus_changed(Focused::Window("a"));
        assert!(active.settle());
        active.focus_changed(Focused::Window("b"));
        active.focus_changed(Focused::Nothing);
        active.focus_changed(Focused::Window("a"));
        assert!(!active.settle(), "a → b → nothing → a within one turn");
        assert_eq!(active.get(), Some(&"a"));
        active.focus_changed(Focused::Window("b"));
        assert!(active.settle());
        assert!(!active.settle(), "settled once");
    }

    #[test]
    fn focus_seq_orders_windows_by_how_recently_they_were_active() {
        let (a, b, c) = (WindowFacts::default(), WindowFacts::default(), WindowFacts::default());
        let now = std::time::Duration::from_millis(1000);
        a.stamp_focus(now);
        b.stamp_focus(now);
        c.stamp_focus(now + std::time::Duration::from_millis(5));
        a.stamp_focus(now + std::time::Duration::from_millis(9));
        let never = WindowFacts::default();
        let mut windows: Vec<Window> = [("a", &a), ("b", &b), ("c", &c), ("never", &never)]
            .into_iter()
            .map(|(id, facts)| {
                window(
                    WindowInput {
                        focus_seq: facts.focus_stamp(),
                        last_focused_ms: facts.last_focused().map(|time| time.as_millis() as u64),
                        ..input(id, at(0, 0, 10, 10))
                    },
                    &[],
                )
            })
            .collect();
        windows.sort_by_key(|window| std::cmp::Reverse(window.focus_seq));
        let order: Vec<&str> = windows.iter().map(|window| window.id.as_str()).collect();
        assert_eq!(order, ["a", "c", "b", "never"], "most recently active first");
        assert_eq!(windows[3].focus_seq, 0);
        assert_eq!(windows[3].last_focused_ms, None);
        assert_eq!(windows[0].last_focused_ms, Some(1009));
    }

    #[test]
    fn workspaces_are_labelled_and_ordered() {
        let info = |number: Option<u32>, name: Option<&str>, reference: &str| WorkspaceInfo::<&str> {
            id: ModelWorkspaceId(0),
            number,
            name: name.map(str::to_owned),
            special: number.is_none(),
            reference: reference.into(),
            output: Some("DP-1".into()),
            active: false,
            focused: false,
            urgent: false,
            persistent: false,
            windows: 2,
            fullscreen: false,
            last_focus: Some("w1"),
        };
        let id = |window: &&str| (*window == "w1").then(|| "id-1".to_owned());
        let mut list = vec![
            workspace(&info(None, Some("magic"), "special:magic"), None, id),
            workspace(&info(Some(10), None, "10"), Some("DP-2".into()), id),
            workspace(&info(Some(2), Some("web"), "2"), None, id),
            workspace(&info(None, Some("a"), "special:a"), None, id),
        ];
        sort_workspaces(&mut list);
        let order: Vec<(&str, &str)> = list.iter().map(|ws| (ws.id.as_str(), ws.label.as_str())).collect();
        assert_eq!(
            order,
            [
                ("2", "web"),
                ("10", "10"),
                ("special:a", "a"),
                ("special:magic", "magic")
            ]
        );
        assert_eq!(list[1].home_output.as_deref(), Some("DP-2"));
        assert_eq!(list[0].last_window.as_deref(), Some("id-1"));
        assert_eq!(list[0].windows, 2);
    }

    #[test]
    fn transforms_are_spelled_as_the_config_spells_them() {
        use crate::backend::apply::parse_transform;
        for transform in [
            Transform::Normal,
            Transform::_90,
            Transform::_180,
            Transform::_270,
            Transform::Flipped,
            Transform::Flipped90,
            Transform::Flipped180,
            Transform::Flipped270,
        ] {
            assert_eq!(parse_transform(transform_name(transform)), Some(transform));
        }
    }

    #[test]
    fn outputs_are_ordered_by_position() {
        let output = |name: &str, x: i32, y: i32| skarn_ipc::model::Output {
            name: name.into(),
            logical: at(x, y, 100, 100),
            ..Default::default()
        };
        let mut outputs = vec![
            output("HDMI-A-1", 1920, 0),
            output("DP-2", 0, 1080),
            output("DP-1", 0, 0),
        ];
        sort_outputs(&mut outputs);
        let names: Vec<&str> = outputs.iter().map(|output| output.name.as_str()).collect();
        assert_eq!(names, ["DP-1", "DP-2", "HDMI-A-1"]);
    }
}
