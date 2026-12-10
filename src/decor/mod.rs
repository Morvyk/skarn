//! Server-side window decorations: a titlebar with the application icon on the left, the
//! title in the centre and minimize / maximize / close buttons on the right, plus a thin
//! border that doubles as the resize handle.
//!
//! Layout: `LEFT: icon   CENTRE: title   RIGHT: minimize maximize close`.
//!
//! # What runs where
//!
//! Everything the GPU can do stays on the GPU: the bar background, the borders and the button
//! hover highlight are [`SolidColorRenderElement`]s (no texture at all), and the icon, title
//! and button glyphs are small textures drawn as [`MemoryRenderBufferRenderElement`]s. The CPU
//! only rasterises those textures, and only when their inputs change:
//!
//! * the title text is shaped and rasterised by [`text::TextRenderer`] (cosmic-text) when the
//!   title, the available width, the colour, the font or the output scale changes, and cached
//!   per window ([`WindowDecoration::title`]);
//! * the icon is decoded once per (source, size) by [`icons::IconLoader`] and cached per
//!   window; the GPU scales it to the icon slot. Its source is picked by [`icons::chain`], the
//!   order the IPC's icon descriptors follow too (02 §14.6), so a titlebar and a panel show the
//!   same icon; X11 windows get their `_NET_WM_ICON` when no desktop entry has an icon;
//! * the button glyphs are drawn once per (button, size, colour) with [`buttons::render_button`]
//!   and shared by all windows.
//!
//! The per-frame cost is assembling a dozen render elements per window, all damage tracked
//! (stable ids, commit counters that only move when something changed).
//!
//! # Geometry
//!
//! A window's *client geometry* (what xdg-shell calls the window geometry) sits inside a
//! *frame*: the titlebar of [`DecorationsConfig::titlebar_height`] logical pixels above it and
//! a border of [`DecorationsConfig::border_width`] all round. The resize handle is
//! [`DecorationsConfig::resize_handle_width`] wide, the border included; the part the border
//! does not cover is an invisible band outside the frame, so a thin border (or none at all)
//! still leaves something to grab. Maximized windows keep the titlebar but lose the border,
//! the resize handle and the rounded corners, so their buffers can still be scanned out;
//! fullscreen windows have no decoration at all. Every function in
//! [`FrameLayout`] works in logical coordinates relative to the frame's top-left corner so
//! the hit tests are unit-testable without a compositor.
//!
//! # Input
//!
//! [`crate::input`] asks [`crate::state::Skarn::decoration_under`] what the pointer is over:
//! the titlebar (drag moves the window, double click toggles maximize), a button (hover
//! highlight, click on release) or a resize edge (drag resizes, the cursor shows the matching
//! resize arrow). Client surfaces always win over decorations of windows below them.
//!
//! # Colour
//!
//! Decorations are sRGB SDR content; on HDR outputs the shader converts them like any SDR
//! window (see `docs/HDR.md`), so they look the same in both modes.

pub mod buttons;
pub mod icons;
pub mod image;
pub mod text;
pub mod toplevel_icon;

use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap},
    sync::Arc,
    thread::JoinHandle,
    time::Instant,
};

use serde::{Deserialize, Serialize};
use smithay::{
    backend::renderer::{
        element::{
            memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
            solid::SolidColorRenderElement,
            Id, Kind,
        },
        utils::CommitCounter,
        Color32F,
    },
    desktop::Window,
    reexports::{
        calloop::{
            channel::{self, Event},
            ping::{make_ping, PingSource},
        },
        wayland_server::protocol::wl_buffer::WlBuffer,
    },
    utils::{Logical, Physical, Point, Rectangle, Scale, Size},
    wayland::shm::{with_buffer_contents, BufferData},
};
use tracing::{debug, info, warn};

use crate::{
    backend::render_elements::{ColorManaged, SkarnRenderElement},
    color::{ImageDescription, OutputColorState},
    render::{CornerClip, ShadowParams, VulkanRenderer},
    shadows::ShadowLook,
    shell::ResizeEdge,
    state::Skarn,
    ui::kit::{
        image::{Fit, ImageKey, ImageStore},
        paint::{faded_premultiplied, shadow_geometry, ShadowPart},
        raster::{self, Raster, RasterDone, RasterJob, Submitted},
        FontFamily,
    },
};

pub use buttons::Button;
pub use image::{Image, Rgba};
use icons::IconLoader;
use text::{FontSpec, TextRenderer};

/// What an icon lookup that never blocks finds ([`Decorations::icon_async`]).
pub use raster::Lookup as IconLookup;

/// `[decorations]` in the config file.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct DecorationsConfig {
    /// Height of the titlebar in logical pixels.
    pub titlebar_height: i32,
    /// Width of the border around the frame in logical pixels.
    pub border_width: i32,
    /// Width of the resize handle around the frame in logical pixels, the border included:
    /// whatever the border does not cover is an invisible band outside it.
    pub resize_handle_width: i32,
    /// Radius of the frame's outer corners in logical pixels (0 = square).
    pub corner_radius: i32,
    /// Font family of the title (`""`: the fontconfig `sans-serif` default).
    pub font: String,
    /// Font size of the title in logical pixels.
    pub font_size: f32,
    /// Whether the title is bold.
    pub bold: bool,
    /// Icon theme name (`""`: the GTK/GNOME setting, then `hicolor`).
    pub icon_theme: String,
    /// Titlebar and border colour of the focused window.
    pub active_background: Rgba,
    /// Titlebar and border colour of unfocused windows.
    pub inactive_background: Rgba,
    /// Title and button glyph colour of the focused window.
    pub active_text: Rgba,
    /// Title and button glyph colour of unfocused windows.
    pub inactive_text: Rgba,
    /// Highlight behind a hovered minimize/maximize button.
    pub button_hover: Rgba,
    /// Highlight behind a hovered close button.
    pub close_hover: Rgba,
    /// Border colour of the focused window. Only a border: the dialogs' and the panel's accent is
    /// [`DecorationsConfig::accent`] (contract A4).
    pub active_border: Rgba,
    /// Border colour of unfocused windows.
    pub inactive_border: Rgba,
    /// The accent of Skarn's dialogs and of the panel: selections, focus rings, primary buttons,
    /// switched-on switches, progress (Breeze's `DecorationFocus`).
    pub accent: Rgba,
    // The panel's colours (contract A4, 03 §1.4), with Breeze Dark's values. The panel keeps each
    // colour's alpha; its theme (KIT.1) holds `panel_popup_background` at 90 % or more and
    // `panel_desktop` opaque.
    /// The bar.
    pub panel_background: Rgba,
    /// Popups, toasts, menus and the panel's dialogs.
    pub panel_popup_background: Rgba,
    /// Cards, tiles and fields.
    pub panel_card: Rgba,
    /// A hovered card or button.
    pub panel_card_hover: Rgba,
    /// A selected card, an open button, the current tab.
    pub panel_card_active: Rgba,
    /// The bar's top line and card edges.
    pub panel_border: Rgba,
    /// Dividers, slider and ring tracks.
    pub panel_divider: Rgba,
    /// Text.
    pub panel_text: Rgba,
    /// Secondary text.
    pub panel_subtext: Rgba,
    /// Text and glyphs on the accent.
    pub panel_on_accent: Rgba,
    /// Danger, errors, critical notifications, high readings.
    pub panel_negative: Rgba,
    /// Warnings, stale data, middling readings.
    pub panel_neutral: Rgba,
    /// Success.
    pub panel_positive: Rgba,
    /// Behind the wallpaper, and behind the lock screen without one.
    pub panel_desktop: Rgba,
}

impl Default for DecorationsConfig {
    fn default() -> Self {
        DecorationsConfig {
            titlebar_height: 30,
            border_width: 0,
            resize_handle_width: 8,
            corner_radius: 6,
            font: String::new(),
            font_size: 13.0,
            bold: false,
            icon_theme: String::new(),
            // Breeze Dark (`/usr/share/color-schemes/BreezeDark.colors`, contract A4) as KWin's
            // Breeze titlebars paint it: `[Colors:Header]` BackgroundNormal, `[Colors:Header]
            // [Inactive]` BackgroundNormal, ForegroundNormal and ForegroundInactive (the scheme's
            // `[WM]` colours are only used by schemes without a Header group).
            active_background: Rgba::rgb(0x29, 0x2c, 0x30),
            inactive_background: Rgba::rgb(0x20, 0x23, 0x26),
            active_text: Rgba::rgb(0xfc, 0xfc, 0xfc),
            inactive_text: Rgba::rgb(0xa1, 0xa9, 0xb1),
            button_hover: Rgba::rgba(0xff, 0xff, 0xff, 0x28),
            // ForegroundNegative.
            close_hover: Rgba::rgb(0xda, 0x44, 0x53),
            // DecorationFocus, and the inactive titlebar's colour.
            active_border: Rgba::rgb(0x3d, 0xae, 0xe9),
            inactive_border: Rgba::rgb(0x20, 0x23, 0x26),
            accent: Rgba::rgb(0x3d, 0xae, 0xe9),
            // `[Colors:Window] BackgroundNormal` at 94 % and 96 %; white at 5, 10, 25 (the accent),
            // 8 and 10 %; ForegroundNormal and ForegroundInactive; the port's text on the accent
            // (UX §14); ForegroundNegative, ForegroundNeutral, ForegroundPositive.
            panel_background: Rgba::rgba(0x20, 0x23, 0x26, 0xf0),
            panel_popup_background: Rgba::rgba(0x20, 0x23, 0x26, 0xf5),
            panel_card: Rgba::rgba(0xff, 0xff, 0xff, 0x0d),
            panel_card_hover: Rgba::rgba(0xff, 0xff, 0xff, 0x1a),
            panel_card_active: Rgba::rgba(0x3d, 0xae, 0xe9, 0x40),
            panel_border: Rgba::rgba(0xff, 0xff, 0xff, 0x14),
            panel_divider: Rgba::rgba(0xff, 0xff, 0xff, 0x1a),
            panel_text: Rgba::rgb(0xfc, 0xfc, 0xfc),
            panel_subtext: Rgba::rgb(0xa1, 0xa9, 0xb1),
            panel_on_accent: Rgba::rgb(0x1b, 0x1e, 0x20),
            panel_negative: Rgba::rgb(0xda, 0x44, 0x53),
            panel_neutral: Rgba::rgb(0xf6, 0x74, 0x00),
            panel_positive: Rgba::rgb(0x27, 0xae, 0x60),
            panel_desktop: Rgba::rgb(0x1b, 0x1e, 0x20),
        }
    }
}

impl DecorationsConfig {
    /// Every colour key with its value, for `skarn --check-config` (`#rrggbb`, or `#rrggbbaa`
    /// when not opaque), in the file's order.
    pub fn describe_colours(&self) -> String {
        let colours = [
            ("active_background", self.active_background),
            ("active_text", self.active_text),
            ("inactive_background", self.inactive_background),
            ("inactive_text", self.inactive_text),
            ("button_hover", self.button_hover),
            ("close_hover", self.close_hover),
            ("active_border", self.active_border),
            ("inactive_border", self.inactive_border),
            ("accent", self.accent),
            ("panel_background", self.panel_background),
            ("panel_popup_background", self.panel_popup_background),
            ("panel_card", self.panel_card),
            ("panel_card_hover", self.panel_card_hover),
            ("panel_card_active", self.panel_card_active),
            ("panel_border", self.panel_border),
            ("panel_divider", self.panel_divider),
            ("panel_text", self.panel_text),
            ("panel_subtext", self.panel_subtext),
            ("panel_on_accent", self.panel_on_accent),
            ("panel_negative", self.panel_negative),
            ("panel_neutral", self.panel_neutral),
            ("panel_positive", self.panel_positive),
            ("panel_desktop", self.panel_desktop),
        ];
        let hex = |Rgba { r, g, b, a }: Rgba| match a {
            255 => format!("#{r:02x}{g:02x}{b:02x}"),
            _ => format!("#{r:02x}{g:02x}{b:02x}{a:02x}"),
        };
        colours
            .iter()
            .map(|(key, colour)| format!("{key}={}", hex(*colour)))
            .collect::<Vec<_>>()
            .join(" ")
    }
    /// The config with sane bounds applied (a negative or absurd value in the file must not
    /// break layout maths).
    fn sanitised(&self) -> DecorationsConfig {
        DecorationsConfig {
            titlebar_height: self.titlebar_height.clamp(12, 200),
            border_width: self.border_width.clamp(0, 64),
            resize_handle_width: self.resize_handle_width.clamp(0, 64),
            corner_radius: self.corner_radius.clamp(0, 64),
            font_size: if self.font_size.is_finite() { self.font_size.clamp(4.0, 96.0) } else { 13.0 },
            ..self.clone()
        }
    }
}

/// What part of a decoration a point is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecorationHit {
    /// The titlebar (not a button): drag to move, double click to maximize.
    Titlebar,
    /// One of the buttons.
    Button(Button),
    /// A border or corner: drag to resize.
    Resize(ResizeEdge),
}

/// The logical layout of one window's frame, relative to the frame's top-left corner.
///
/// The frame is a border of `border` logical pixels around the titlebar and the client area:
///
/// ```text
/// +--------------------------------------+  <- border (top strip)
/// |  icon   title            _  []  x    |  <- titlebar, top corners rounded
/// |                                      |
/// |            client surface            |  <- bottom corners rounded
/// +--------------------------------------+  <- border (bottom strip)
/// ```
///
/// The outer corners of the frame are rounded with [`FrameLayout::radius`], the titlebar's
/// top corners and the client's bottom corners with [`FrameLayout::inner_radius`] (the outer
/// radius minus the border width), so the border keeps a constant thickness around the curve.
/// Maximized windows have neither a border nor rounded corners (and fullscreen windows have
/// no frame at all), so their client buffers stay eligible for direct scanout.
/// The border is drawn as four strips plus four corner patches rather than one rectangle
/// behind the window, so a translucent client shows the desktop through it and not the border
/// colour. The two bottom patches are the exception: they fill the gap between the outer and
/// the inner arc, and reach under the client's rounded corner by the inner radius, so the
/// border wraps that corner instead of leaving a notch of desktop in it.
///
/// The resize handle is the border plus [`FrameLayout::handle_margin`] outside it: an
/// invisible band that is not part of the frame's size (nothing is drawn there and nothing is
/// placed around it) but that [`FrameLayout::hit_test`] answers for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrameLayout {
    /// Titlebar height.
    pub titlebar_height: i32,
    /// Border width (0 when maximized).
    pub border: i32,
    /// How far the resize handle reaches past the frame's outer edge: the part of
    /// [`DecorationsConfig::resize_handle_width`] the border does not cover (0 when maximized).
    pub handle_margin: i32,
    /// Radius of the frame's outer corners.
    pub radius: i32,
    /// Radius of the titlebar's top corners and the client's bottom corners.
    pub inner_radius: i32,
    /// Size of the whole frame.
    pub size: Size<i32, Logical>,
    /// The client geometry inside the frame.
    pub client: Rectangle<i32, Logical>,
    /// The titlebar, inside the border.
    pub titlebar: Rectangle<i32, Logical>,
    /// Border strips: top, bottom, left, right (`None` when maximized).
    pub borders: Option<[Rectangle<i32, Logical>; 4]>,
    /// Squares filling the frame corners between the outer and the inner rounding; drawn in
    /// the border colour behind the titlebar and the client (`None` without a rounded border).
    pub corner_patches: Option<[Rectangle<i32, Logical>; 4]>,
    /// Minimize, maximize and close buttons, left to right.
    pub buttons: [Rectangle<i32, Logical>; 3],
    /// The icon slot.
    pub icon: Rectangle<i32, Logical>,
    /// The region the title may occupy (between the icon and the buttons).
    pub title_area: Rectangle<i32, Logical>,
}

impl FrameLayout {
    /// Lays out a frame around a client area of `client_size`.
    ///
    /// `titlebar` is false for a window that draws its own decorations: it keeps the border
    /// and the resize handle, which is what makes it resizable with the pointer, but gets no
    /// titlebar and no buttons. Its frame is still rounded, so the border follows the same
    /// outline as every other window instead of squaring off around a rounded client; without
    /// a border nothing is drawn, but the client area is still clipped to the same radius.
    pub fn new(
        config: &DecorationsConfig,
        client_size: Size<i32, Logical>,
        maximized: bool,
        titlebar: bool,
    ) -> FrameLayout {
        let config = config.sanitised();
        let h = if titlebar { config.titlebar_height } else { 0 };
        let b = if maximized { 0 } else { config.border_width };
        // A maximized window cannot be resized, so it has no handle; otherwise whatever part of
        // the handle the border does not cover lies outside it.
        let handle_margin = if maximized { 0 } else { (config.resize_handle_width - b).max(0) };
        let client_size = Size::from((client_size.w.max(1), client_size.h.max(1)));
        let width = client_size.w + 2 * b;
        let height = client_size.h + h + 2 * b;
        // A maximized window is square, like a fullscreen one: its edges are the screen's,
        // so there is nothing to round, and a square client area keeps its buffer eligible
        // for direct scanout. A self-decorated window without a border is still clipped to the
        // configured radius, so every window has the same corners.
        let radius = if maximized {
            0
        } else {
            config.corner_radius.clamp(0, width.min(height) / 2)
        };
        let inner_radius = (radius - b).max(0);
        let client = Rectangle::new((b, b + h).into(), client_size);
        let titlebar = Rectangle::new((b, b).into(), (client_size.w, h).into());
        let borders = (b > 0).then(|| {
            [
                Rectangle::new((0, 0).into(), (width, b).into()),
                Rectangle::new((0, height - b).into(), (width, b).into()),
                Rectangle::new((0, b).into(), (b, height - 2 * b).into()),
                Rectangle::new((width - b, b).into(), (b, height - 2 * b).into()),
            ]
        });
        // The patch covers the corner square the strips leave open between the outer arc and
        // the inner one; it is exactly the outer radius wide (border + inner radius).
        let patch = b + inner_radius;
        let corner_patches = (b > 0 && radius > 0).then(|| {
            let size = Size::from((patch, patch));
            [
                Rectangle::new((0, 0).into(), size),
                Rectangle::new((width - patch, 0).into(), size),
                Rectangle::new((width - patch, height - patch).into(), size),
                Rectangle::new((0, height - patch).into(), size),
            ]
        });
        let button = Size::from((h, h));
        let right = b + client_size.w;
        let buttons = [
            Rectangle::new((right - 3 * h, b).into(), button),
            Rectangle::new((right - 2 * h, b).into(), button),
            Rectangle::new((right - h, b).into(), button),
        ];
        let pad = (h / 8).max(2);
        let icon_size = (h - 2 * pad).max(0);
        let icon = Rectangle::new((b + pad + 2, b + pad).into(), (icon_size, icon_size).into());
        let title_x = icon.loc.x + icon.size.w + pad;
        let title_end = right - 3 * h - pad;
        let title_area = Rectangle::new((title_x, b).into(), ((title_end - title_x).max(0), h).into());
        FrameLayout {
            titlebar_height: h,
            border: b,
            handle_margin,
            radius,
            inner_radius,
            size: (width, height).into(),
            client,
            titlebar,
            borders,
            corner_patches,
            buttons,
            icon,
            title_area,
        }
    }

    /// Corner radii of the frame's outer edge (all four corners).
    pub fn outer_radii(&self) -> [f32; 4] {
        [self.radius as f32; 4]
    }

    /// Corner radii of the titlebar: rounded at the top, square where the client meets it.
    pub fn titlebar_radii(&self) -> [f32; 4] {
        let r = self.inner_radius as f32;
        [r, r, 0.0, 0.0]
    }

    /// Corner radii of the client area: square where the titlebar meets it, rounded at the
    /// bottom. A frame without a titlebar (a self-decorated window) is rounded all round,
    /// so its client follows the same outline as the border.
    pub fn client_radii(&self) -> [f32; 4] {
        let r = self.inner_radius as f32;
        if self.titlebar_height > 0 {
            [0.0, 0.0, r, r]
        } else {
            [r; 4]
        }
    }

    /// The button at `point`, if any.
    pub fn button_at(&self, point: Point<f64, Logical>) -> Option<Button> {
        Button::ALL
            .iter()
            .zip(self.buttons.iter())
            .find(|(_, rect)| rect.to_f64().contains(point))
            .map(|(button, _)| *button)
    }

    /// What `point` (relative to the frame origin) is on: `None` inside the client area and
    /// outside the frame and its resize handle.
    pub fn hit_test(&self, point: Point<f64, Logical>) -> Option<DecorationHit> {
        let (x, y) = (point.x, point.y);
        let (w, h) = (self.size.w as f64, self.size.h as f64);
        let m = self.handle_margin as f64;
        let reach = Rectangle::<f64, Logical>::new((-m, -m).into(), (w + 2.0 * m, h + 2.0 * m).into());
        if !reach.contains(point) || self.client.to_f64().contains(point) {
            return None;
        }
        let b = self.border as f64;
        // The resize handle is the border ring and the invisible band outside it. The corner
        // zones only extend along the handle, so they never eat into the titlebar where the
        // buttons are.
        if x < b || x >= w - b || y < b || y >= h - b {
            let corner = (b.max(12.0)).min(w / 2.0).min(h / 2.0);
            let left = x < corner;
            let right = x >= w - corner;
            let top = y < corner;
            let bottom = y >= h - corner;
            let edge = match (left, right, top, bottom) {
                (true, _, true, _) => ResizeEdge::TOP_LEFT,
                (_, true, true, _) => ResizeEdge::TOP_RIGHT,
                (true, _, _, true) => ResizeEdge::BOTTOM_LEFT,
                (_, true, _, true) => ResizeEdge::BOTTOM_RIGHT,
                _ if x < b => ResizeEdge::LEFT,
                _ if x >= w - b => ResizeEdge::RIGHT,
                _ if y < b => ResizeEdge::TOP,
                _ => ResizeEdge::BOTTOM,
            };
            return Some(DecorationHit::Resize(edge));
        }
        if let Some(button) = self.button_at(point) {
            return Some(DecorationHit::Button(button));
        }
        if self.titlebar.to_f64().contains(point) {
            return Some(DecorationHit::Titlebar);
        }
        None
    }
}

/// The frame of `window` for its current state, or `None` when it has none: a fullscreen
/// window, an override-redirect window (an X11 menu or tooltip), one that has not mapped a
/// buffer yet, a maximized self-decorated window, or a self-decorated window without a border
/// and without an invisible resize handle.
///
/// A window that draws its own decorations still gets the border and the resize handle, so
/// it can be resized with the pointer like any other; only the titlebar is left to the
/// client. Without a border its frame is empty (nothing drawn, nothing rounded, the client
/// at the origin) and only the invisible handle around it remains. A window that cannot
/// change size gets no invisible handle: it would only swallow the clicks meant for what lies
/// around it.
pub fn frame_layout_for(config: &DecorationsConfig, window: &Window) -> Option<FrameLayout> {
    if crate::window::is_fullscreen(window)
        || crate::window::is_override_redirect(window)
        || window.geometry().size.is_empty()
    {
        return None;
    }
    let titlebar = crate::window::wants_decorations(window);
    let maximized = crate::window::is_maximized(window);
    let fixed_size = crate::window::is_fixed_size(window);
    let sanitised = config.sanitised();
    let handle = sanitised.resize_handle_width > 0 && !fixed_size;
    if !titlebar && (maximized || (sanitised.border_width == 0 && !handle)) {
        return None;
    }
    let mut layout = FrameLayout::new(config, window.geometry().size, maximized, titlebar);
    if fixed_size {
        layout.handle_margin = 0;
    }
    Some(layout)
}

/// The frame rectangle (global logical coordinates) around a client geometry.
#[cfg_attr(not(test), allow(dead_code))]
pub fn frame_rect(config: &DecorationsConfig, client: Rectangle<i32, Logical>, maximized: bool) -> Rectangle<i32, Logical> {
    let layout = FrameLayout::new(config, client.size, maximized, true);
    Rectangle::new(client.loc - layout.client.loc, layout.size)
}

/// The size a client area must have so that its frame fills `frame_size`.
pub fn client_size_for_frame(config: &DecorationsConfig, frame_size: Size<i32, Logical>, maximized: bool) -> Size<i32, Logical> {
    let config = config.sanitised();
    let b = if maximized { 0 } else { config.border_width };
    Size::from((
        (frame_size.w - 2 * b).max(1),
        (frame_size.h - config.titlebar_height - 2 * b).max(1),
    ))
}

/// A logical rectangle at `origin` in physical output coordinates. Both corners are rounded
/// (rather than the location and the size separately) so neighbouring parts share an edge at
/// fractional scales instead of leaving a seam.
pub fn physical_rect(
    origin: Point<i32, Logical>,
    rect: Rectangle<i32, Logical>,
    scale: Scale<f64>,
) -> Rectangle<i32, Physical> {
    let top_left = (origin + rect.loc).to_f64().to_physical(scale).to_i32_round();
    let bottom_right = (origin + rect.loc + rect.size.to_point())
        .to_f64()
        .to_physical(scale)
        .to_i32_round();
    Rectangle::<i32, Physical>::from_extremities(top_left, bottom_right)
}

/// What is under the pointer: a client surface (with its global origin), a decoration, or one of
/// the panel's surfaces (02 §9.1).
#[derive(Debug, Clone)]
pub enum PointerTarget {
    Surface(smithay::reexports::wayland_server::protocol::wl_surface::WlSurface, Point<f64, Logical>),
    Decoration(Window, DecorationHit),
    Shell(crate::panel::host::ShellHit),
}

/// What a window's icon can come from; [`icons::chain`] orders it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IconSource {
    /// Icon name set through `xdg_toplevel_icon_v1`.
    pub name: Option<String>,
    /// Pixel buffers set through `xdg_toplevel_icon_v1` (edge size in pixels, image).
    pub buffers: Vec<(u32, Arc<Image>)>,
    /// The toplevel's app id (looked up through its `.desktop` file).
    pub app_id: String,
    /// The images of an X11 window's `_NET_WM_ICON` (largest side in pixels, image).
    pub x11: Vec<(u32, Arc<Image>)>,
    /// The app id of the sandbox the client connected through, which names its desktop entry
    /// exactly.
    pub sandbox_app_id: Option<String>,
    /// `WM_CLASS` class and instance of an X11 window; `None` for a Wayland window.
    pub x11_class: Option<(String, String)>,
    /// What to show when none of the above gives an icon: the mark of the window's protocol.
    /// `None` (the titlebars, everything that is not a window): nothing is shown then.
    pub fallback: Option<icons::ProtocolIcon>,
}

impl IconSource {
    /// The facts [`icons::chain`] orders.
    pub fn facts(&self) -> icons::IconFacts<'_> {
        icons::IconFacts {
            toplevel_name: self.name.as_deref(),
            has_buffers: !self.buffers.is_empty(),
            app_id: &self.app_id,
            sandbox_app_id: self.sandbox_app_id.as_deref(),
            x11_class: self
                .x11_class
                .as_ref()
                .map(|(class, instance)| (class.as_str(), instance.as_str())),
            has_x11_pixels: !self.x11.is_empty(),
        }
    }
}

/// The image of `images` (edge size, image) to show at `size_px`: the smallest at least that
/// large, else the largest.
pub fn best_image(images: &[(u32, Arc<Image>)], size_px: u32) -> Option<&Arc<Image>> {
    images
        .iter()
        .filter(|(size, _)| *size >= size_px)
        .min_by_key(|(size, _)| *size)
        .or_else(|| images.iter().max_by_key(|(size, _)| *size))
        .map(|(_, image)| image)
}

/// A rasterised title kept until its inputs change (`None`: nothing could be rendered, also
/// cached so a title that does not fit is not re-shaped every frame).
struct CachedTitle {
    key: (String, u32, Rgba, i32, u64),
    rendered: Option<(MemoryRenderBuffer, Size<i32, Logical>)>,
}

/// A decoded icon kept until its inputs change (`None`: no icon).
struct CachedIcon {
    key: (u64, u32, u64),
    buffer: Option<(MemoryRenderBuffer, Size<i32, Logical>)>,
}

/// Icon buffers larger than this edge (pixels) are ignored: a client must not make the
/// compositor copy and upload gigabytes through `xdg_toplevel_icon_v1`.
pub const MAX_ICON_EDGE: u32 = 1024;

/// A solid-colour rectangle with a stable render element id and a commit counter that only
/// moves when the size or colour changes, so the damage tracker redraws it only then.
///
/// Unlike `SolidColorBuffer` + `from_buffer` (which round the location and the size
/// separately) the element geometry is built from the rounded far edge as well, so at
/// fractional output scales the bar meets the client surface without a seam. The compositor's
/// own dialogs draw their fills with it too.
#[derive(Debug)]
pub(crate) struct SolidPart {
    id: Id,
    commit: CommitCounter,
    size: Size<i32, Logical>,
    color: Color32F,
}

impl SolidPart {
    pub(crate) fn new() -> SolidPart {
        SolidPart {
            id: Id::new(),
            commit: CommitCounter::default(),
            size: Size::from((1, 1)),
            color: Color32F::TRANSPARENT,
        }
    }

    pub(crate) fn update(&mut self, size: Size<i32, Logical>, color: Color32F) {
        if size != self.size || color != self.color {
            self.size = size;
            self.color = color;
            self.commit.increment();
        }
    }

    /// The element for the part at `rect` (frame-local logical), given the frame origin
    /// relative to the output and the output scale.
    pub(crate) fn element(
        &self,
        origin: Point<i32, Logical>,
        rect: Rectangle<i32, Logical>,
        scale: Scale<f64>,
    ) -> SolidColorRenderElement {
        self.element_at(physical_rect(origin, rect, scale))
    }

    /// The element for the part covering `geometry` (physical, relative to the output): the
    /// kit's painter, which slides surfaces by whole physical pixels, computes it itself.
    pub(crate) fn element_at(&self, geometry: Rectangle<i32, Physical>) -> SolidColorRenderElement {
        SolidColorRenderElement::new(self.id.clone(), geometry, self.commit, self.color, Kind::Unspecified)
    }

    /// The commit counter, which moves only when the size or the colour changes.
    #[cfg(test)]
    pub(crate) fn commit(&self) -> CommitCounter {
        self.commit
    }
}

/// Per-window decoration state, stored in the window's user data.
pub struct WindowDecoration {
    /// The button under the pointer.
    pub hover: Option<Button>,
    /// The button pressed with the left mouse button (activated on release over it).
    pub pressed: Option<Button>,
    /// The toplevel's title.
    pub title: String,
    /// Where the icon comes from.
    pub icon_source: IconSource,
    /// `xdg_toplevel_icon_v1` set a new icon; the next commit reads it.
    pub icon_dirty: bool,
    /// Incremented whenever [`WindowDecoration::icon_source`] changes (cache key).
    icon_generation: u64,
    bar: SolidPart,
    /// Border strips: top, bottom, left, right.
    borders: [SolidPart; 4],
    /// Corner patches filling the gap between the outer and the inner rounding.
    patches: [SolidPart; 4],
    hover_background: SolidPart,
    cached_title: Option<CachedTitle>,
    cached_icon: Option<CachedIcon>,
    /// The window's shadow elements, one per scale it is drawn at (the scale in thousandths):
    /// see [`WindowDecoration::shadow_part`].
    shadows: Vec<(i32, ShadowPart)>,
}

impl Default for WindowDecoration {
    fn default() -> Self {
        WindowDecoration {
            hover: None,
            pressed: None,
            title: String::new(),
            icon_source: IconSource::default(),
            icon_dirty: true,
            icon_generation: 0,
            bar: SolidPart::new(),
            borders: std::array::from_fn(|_| SolidPart::new()),
            patches: std::array::from_fn(|_| SolidPart::new()),
            hover_background: SolidPart::new(),
            cached_title: None,
            cached_icon: None,
            shadows: Vec::new(),
        }
    }
}

impl WindowDecoration {
    /// The most scales a window's shadow keeps an element for.
    const SHADOW_SCALES: usize = 4;

    /// The state of the shadow's element in a list drawn at `scale_key` (the scale in
    /// thousandths). One per scale: the display and a capture at another scale (or two outputs
    /// the window is on) would otherwise take turns at changing one element, and damage it on
    /// every frame.
    fn shadow_part(&mut self, scale_key: i32) -> &mut ShadowPart {
        if let Some(at) = self.shadows.iter().position(|(key, _)| *key == scale_key) {
            return &mut self.shadows[at].1;
        }
        if self.shadows.len() >= WindowDecoration::SHADOW_SCALES {
            self.shadows.remove(0);
        }
        self.shadows.push((scale_key, ShadowPart::new()));
        let last = self.shadows.len() - 1;
        &mut self.shadows[last].1
    }

    /// Replaces the icon source (no-op when unchanged).
    pub fn set_icon_source(&mut self, source: IconSource) {
        if self.icon_source != source {
            self.icon_source = source;
            self.icon_generation += 1;
        }
    }
}

type WindowDecorationCell = RefCell<WindowDecoration>;

/// Runs `f` on the decoration state of `window` (created on first use).
pub fn with_decoration<T>(window: &Window, f: impl FnOnce(&mut WindowDecoration) -> T) -> T {
    window.user_data().insert_if_missing(WindowDecorationCell::default);
    let cell = window
        .user_data()
        .get::<WindowDecorationCell>()
        .expect("decoration state was inserted above");
    f(&mut cell.borrow_mut())
}

/// The text renderer, loaded on a thread at startup because scanning the system fonts takes
/// a while and nothing needs text before the first window appears. The titles and the dialogs
/// wait for it on first use ([`Decorations::text_renderer`]); the panel never does
/// ([`Decorations::text_ready`]).
enum TextState {
    Loading(JoinHandle<TextRenderer>),
    Ready(Box<TextRenderer>),
    Failed,
}

/// Compositor-wide decoration resources: the config, the text renderer, the icon loader and
/// the shared button glyph cache. The compositor's own dialogs take their fonts, text and
/// icons from here too, so they follow `[decorations]`.
pub struct Decorations {
    config: DecorationsConfig,
    /// Bumped on every config change; part of every cache key.
    generation: u64,
    text: TextState,
    icons: IconLoader,
    glyphs: HashMap<(Button, bool, u32, Rgba), MemoryRenderBuffer>,
    /// Pinged by the font loader thread when it is done, until the panel's host takes it
    /// ([`Decorations::take_fonts_loaded`]).
    fonts_loaded: Option<PingSource>,
    /// `[shadows]`'s look for windows ([`Decorations::window_shadow`]).
    window_shadow: ShadowLook,
    /// `[panel] font`, trimmed (`""`: fontconfig's monospace), for [`FontFamily::Panel`].
    panel_font: String,
    /// The family of [`FontFamily::Glyphs`] for `panel_font`, once the fonts are there to look
    /// for it ([`TextRenderer::glyphs_family`]); `None` until then (the panel font meanwhile).
    glyphs_font: Option<String>,
    /// The `skarn-ui-raster` thread (02 §5.3): icons, SVGs, downscales and local time offsets
    /// off the main thread, once Skarn enabled it ([`Skarn::enable_ui_raster`]).
    raster: Raster,
    /// Which icon cache the icon lookups in flight are for: bumped whenever the cache is dropped,
    /// so an answer for the old one is thrown away.
    icon_epoch: u64,
    /// The kit's pictures (02 §5.2).
    images: ImageStore,
    /// The local time zone's offset from UTC (seconds) by the minute it holds for (its first Unix
    /// second), from the raster thread (02 §10.4).
    local_offsets: BTreeMap<i64, i32>,
}

/// The most minutes [`Decorations::local_offset`] remembers.
const LOCAL_OFFSETS_KEPT: usize = 8;

impl Decorations {
    /// Creates the resources for `config` and starts loading the fonts in the background.
    pub fn new(config: &DecorationsConfig) -> Decorations {
        let config = config.sanitised();
        let icons = IconLoader::new(theme_option(&config));
        let (ping, fonts_loaded) = match make_ping() {
            Ok((ping, source)) => (Some(ping), Some(source)),
            Err(err) => {
                warn!("cannot create the font loader's wakeup ({err}); the panel draws its text late");
                (None, None)
            }
        };
        let loader = std::thread::spawn(move || {
            let renderer = TextRenderer::new();
            // Wakes the loop so the panel, which never waits for the fonts, draws its text now.
            if let Some(ping) = ping {
                ping.ping();
            }
            renderer
        });
        Decorations {
            config,
            generation: 1,
            text: TextState::Loading(loader),
            icons,
            glyphs: HashMap::new(),
            fonts_loaded,
            window_shadow: ShadowLook::OFF,
            panel_font: crate::panel::config::PanelConfig::default().font,
            glyphs_font: None,
            raster: Raster::default(),
            icon_epoch: 0,
            images: ImageStore::default(),
            local_offsets: BTreeMap::new(),
        }
    }

    /// The active (sanitised) config.
    pub fn config(&self) -> &DecorationsConfig {
        &self.config
    }

    /// Applies a new config; returns whether anything changed (the caller repaints and
    /// re-lays out maximized windows when the titlebar height changed).
    pub fn set_config(&mut self, config: &DecorationsConfig) -> bool {
        let config = config.sanitised();
        if config == self.config {
            return false;
        }
        if theme_option(&config) != theme_option(&self.config) {
            let mut icons = IconLoader::new(theme_option(&config));
            // The desktop entries do not depend on the theme.
            icons.share_index_of(&self.icons);
            self.icons = icons;
        } else {
            self.icons.clear();
        }
        // The lookups in flight are for the dropped cache: their answers are thrown away.
        self.icon_epoch += 1;
        self.raster.forget_icons_before(self.icon_epoch);
        self.config = config;
        self.generation += 1;
        self.glyphs.clear();
        true
    }

    /// Bumped on every config change: whatever was drawn from the config (colours, fonts,
    /// icons) is stale once it moves.
    // Read by the compositor's dialogs, which do not exist yet.
    #[allow(dead_code)]
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    /// Whether the text renderer is loaded, without waiting for it (02 §4.1): the panel measures
    /// and draws text only once this is true, and lays out provisionally until then. The loader
    /// thread pings [`Decorations::take_fonts_loaded`]'s source when it finishes, so whoever
    /// registered it knows when to lay out again.
    pub(crate) fn text_ready(&mut self) -> bool {
        let ready = match &self.text {
            TextState::Loading(handle) if handle.is_finished() => {
                // Finished: joining returns at once.
                self.text_renderer().is_some()
            }
            TextState::Loading(_) | TextState::Failed => false,
            TextState::Ready(_) => true,
        };
        if ready && self.glyphs_font.is_none() {
            self.resolve_glyphs_font();
        }
        ready
    }

    /// Looks for the family of [`FontFamily::Glyphs`] (02 §4.4), once per panel font: without
    /// one the icons are drawn with the panel font, tofu where it has none, and a warning says so.
    fn resolve_glyphs_font(&mut self) {
        let panel = self.family_name(FontFamily::Panel).unwrap_or_default();
        let TextState::Ready(renderer) = &self.text else {
            return;
        };
        let family = renderer.glyphs_family(&panel).unwrap_or_else(|| {
            warn!(
                font = panel,
                "the panel font is no Nerd Font and no Nerd symbol font is installed; \
                 the panel's icons may not be drawn"
            );
            panel
        });
        debug!(family, "the panel's icon glyphs");
        self.glyphs_font = Some(family);
    }

    /// The source the font loader thread pings when it is done, once: the panel's host
    /// registers it on the event loop and lays its surfaces out again when it fires. Until it
    /// is registered the ping waits in it.
    // Registered by the panel's host (KIT.7).
    #[allow(dead_code)]
    pub(crate) fn take_fonts_loaded(&mut self) -> Option<PingSource> {
        self.fonts_loaded.take()
    }

    /// Sets the family of [`FontFamily::Panel`] (`[panel] font`); returns whether it changed.
    /// A change moves the generation, since every text drawn in the old family is stale.
    // Called when the panel's config is applied (CFG.3, KIT.7).
    #[allow(dead_code)]
    pub(crate) fn set_panel_font(&mut self, font: &str) -> bool {
        let font = font.trim();
        if font == self.panel_font {
            return false;
        }
        self.panel_font = font.to_owned();
        // Looked for again for the new font, the next time the text is asked for.
        self.glyphs_font = None;
        self.generation += 1;
        true
    }

    /// The name to give fontconfig for `family` (`None`: its sans-serif default).
    pub fn family_name(&self, family: FontFamily) -> Option<String> {
        match family {
            FontFamily::Ui => (!self.config.font.trim().is_empty()).then(|| self.config.font.trim().to_owned()),
            // The glyphs are the panel font's until the fonts are there to look for a Nerd family.
            FontFamily::Glyphs if self.glyphs_font.is_some() => self.glyphs_font.clone(),
            FontFamily::Panel | FontFamily::Glyphs => Some(if self.panel_font.is_empty() {
                "monospace".to_owned()
            } else {
                self.panel_font.clone()
            }),
        }
    }

    /// The text renderer, waiting for the loader thread the first time. The compositor's
    /// dialogs share it with the titles; the panel asks [`Decorations::text_ready`] first and
    /// never waits.
    pub(crate) fn text_renderer(&mut self) -> Option<&mut TextRenderer> {
        if let TextState::Loading(_) = self.text {
            let TextState::Loading(handle) = std::mem::replace(&mut self.text, TextState::Failed) else {
                unreachable!()
            };
            let started = Instant::now();
            match handle.join() {
                Ok(renderer) => {
                    debug!(waited_ms = started.elapsed().as_millis(), "text renderer ready");
                    self.text = TextState::Ready(Box::new(renderer));
                }
                Err(_) => warn!("the font loader thread panicked; titles will not be drawn"),
            }
        }
        match &mut self.text {
            TextState::Ready(renderer) => Some(renderer),
            _ => None,
        }
    }

    /// The title font at output scale `scale`: the configured family, size and weight.
    pub(crate) fn font_spec(&self, scale: f64) -> FontSpec {
        FontSpec {
            family: self.family_name(FontFamily::Ui),
            size_px: self.config.font_size * scale as f32,
            bold: self.config.bold,
        }
    }

    /// The glyph texture of `button` for a button slot of `size_px` physical pixels at output
    /// scale `scale` (the stroke width follows the scale).
    fn glyph(&mut self, button: Button, restore: bool, size_px: u32, scale: f64, color: Rgba) -> MemoryRenderBuffer {
        self.glyphs
            .entry((button, restore, size_px, color))
            .or_insert_with(|| {
                let glyph = ((size_px as f32) * 0.34).round().max(4.0) as u32;
                let stroke = (glyph as f32 / 9.0).max(1.0) * (scale.max(1.0) as f32).sqrt();
                buttons::render_button(button, restore, size_px, glyph, stroke, color).to_memory_buffer(1)
            })
            .clone()
    }

    /// The name of the application with the given xdg `app_id` from its `.desktop` file, for
    /// labels (see [`icons::DesktopIndex::name_for`]).
    pub(crate) fn app_name(&mut self, app_id: &str) -> Option<String> {
        self.icons.app_name(app_id)
    }

    /// The icon theme the titlebars use (`[decorations] icon_theme`, or the detected one).
    pub(crate) fn icon_theme(&self) -> &str {
        self.icons.theme()
    }

    /// The icon thread builds the desktop index ([`Decorations::set_icon_index`]): the loader
    /// does not scan on the main thread meanwhile.
    pub(crate) fn await_icon_index(&mut self) {
        self.icons.await_index();
    }

    /// A new desktop index from the icon thread. Every titlebar icon is looked up again: an app
    /// id may now find an entry it did not before.
    pub(crate) fn set_icon_index(&mut self, index: Arc<icons::DesktopIndex>) {
        self.icons.set_index(index);
        self.generation += 1;
    }

    /// The icon image for `source` at `size_px`, from the first source of its [`icons::chain`]
    /// that yields one.
    pub(crate) fn icon(&mut self, source: &IconSource, size_px: u32) -> Option<Arc<Image>> {
        use skarn_ipc::model::IconSourceKind;

        let index = self.icons.index();
        let chain = icons::chain(&source.facts(), index.as_deref());
        for kind in &chain.order {
            let image = match kind {
                // A theme icon name: a path from a client is never followed (`chain` drops it).
                IconSourceKind::ToplevelName => chain
                    .toplevel_name
                    .and_then(|name| self.icons.load_named(name, size_px)),
                IconSourceKind::ToplevelBuffer => best_image(&source.buffers, size_px).cloned(),
                // The desktop file's `Icon=` may be an absolute path: the entry is the user's.
                IconSourceKind::DesktopEntry => chain
                    .entry_icon
                    .and_then(|icon| self.icons.load_named(icon.as_str(), size_px)),
                IconSourceKind::X11 => best_image(&source.x11, size_px).cloned(),
                _ => None,
            };
            if image.is_some() {
                return image;
            }
        }
        // Nothing of its own: the mark of its protocol, where the caller asked for one.
        source
            .fallback
            .and_then(|mark| self.icons.load_named(mark.reserved_name(), size_px))
    }

    /// Has jobs go to the `skarn-ui-raster` thread from now on, which answers through `sink`
    /// (whose owner hands each answer to [`Decorations::on_raster_done`]). Without it (the
    /// previews, the unit tests) every lookup is done where it is asked, as S1 did.
    pub(crate) fn enable_raster(&mut self, sink: raster::Sink) {
        self.raster.enable(sink);
    }

    /// The icon image for `source` at `size_px`, as [`Decorations::icon`] finds it, without
    /// ever touching the file system here (02 §5.3): the icon loader's cache answers, and a
    /// theme icon it does not have yet is looked up on the raster thread (`Pending`; asked once
    /// however often this is called). A pixel source (an `xdg_toplevel_icon_v1` buffer, an X11
    /// icon) is already in memory and answers at once. Without the raster thread it is
    /// [`Decorations::icon`].
    pub(crate) fn icon_async(&mut self, source: &IconSource, size_px: u32) -> IconLookup {
        use skarn_ipc::model::IconSourceKind;

        if !self.raster.usable() {
            return self
                .icon(source, size_px)
                .map_or(IconLookup::Missing, IconLookup::Ready);
        }
        let index = self.icons.index();
        let chain = icons::chain(&source.facts(), index.as_deref());
        for kind in &chain.order {
            let name = match kind {
                IconSourceKind::ToplevelName => chain.toplevel_name,
                IconSourceKind::DesktopEntry => chain.entry_icon.as_ref().map(|icon| icon.as_str()),
                IconSourceKind::ToplevelBuffer | IconSourceKind::X11 => {
                    let images = if *kind == IconSourceKind::X11 {
                        &source.x11
                    } else {
                        &source.buffers
                    };
                    match best_image(images, size_px) {
                        Some(image) => return IconLookup::Ready(image.clone()),
                        None => continue,
                    }
                }
                _ => None,
            };
            let Some(name) = name.filter(|name| !name.is_empty()) else {
                continue;
            };
            match self.named_icon_async(name, size_px) {
                IconLookup::Missing => continue,
                found => return found,
            }
        }
        // Nothing of its own: the mark of its protocol, where the caller asked for one.
        match source.fallback {
            Some(mark) => self.named_icon_async(mark.reserved_name(), size_px),
            None => IconLookup::Missing,
        }
    }

    /// The icon `name` at `size_px` from the loader's cache, else asked of the raster thread
    /// (`Pending`); `Missing` when it was looked for and is not there.
    fn named_icon_async(&mut self, name: &str, size_px: u32) -> IconLookup {
        match self.icons.cached(name, size_px) {
            Some(Some(image)) => return IconLookup::Ready(image),
            Some(None) => return IconLookup::Missing,
            None => {}
        }
        let job = RasterJob::Icon {
            name: name.to_owned(),
            px: size_px,
            theme: self.icons.theme().to_owned(),
            epoch: self.icon_epoch,
        };
        match self.raster.submit(job) {
            Submitted::Queued | Submitted::InFlight => IconLookup::Pending,
            // The thread is gone: S1's lookup, here, for the rest of the session.
            Submitted::Unavailable(_) => self
                .icons
                .load_named(name, size_px)
                .map_or(IconLookup::Missing, IconLookup::Ready),
        }
    }

    /// The raster thread answered: its result goes where it belongs (the icon loader's cache,
    /// the image store, the local offsets). Returns whether anything drawn may change (the
    /// caller repaints). Not for the local offsets: the panel's clock reads them, and draws what
    /// shows the time again when they changed it.
    pub(crate) fn on_raster_done(&mut self, done: RasterDone) -> bool {
        self.raster.answered(&done);
        match done {
            RasterDone::Icon { name, px, epoch, image } => {
                if epoch != self.icon_epoch {
                    return false;
                }
                self.icons.insert_named(&name, px, image);
            }
            RasterDone::Svg { key, size, fit, image } => self.images.set_svg_raster(key, size, fit, image),
            RasterDone::Downscale { key, to, image } => self.images.set_downscaled(key, to, image),
            RasterDone::LocalOffsets(offsets) => {
                for (unix_s, offset) in offsets {
                    self.local_offsets.insert(unix_s - unix_s.rem_euclid(60), offset);
                }
                while self.local_offsets.len() > LOCAL_OFFSETS_KEPT {
                    self.local_offsets.pop_first();
                }
                return false;
            }
        }
        true
    }

    /// The kit's pictures.
    pub(crate) fn images(&self) -> &ImageStore {
        &self.images
    }

    /// The kit's pictures, to define, register and forget them.
    pub(crate) fn images_mut(&mut self) -> &mut ImageStore {
        &mut self.images
    }

    /// The bundled SVG `key` rasterised at `size` pixels with `fit`, on the raster thread when
    /// there is one (`Pending` until it answers).
    pub(crate) fn svg_image(&mut self, key: ImageKey, size: (u32, u32), fit: Fit) -> IconLookup {
        if let Some(made) = self.images.svg_raster(key, size, fit) {
            return made.map_or(IconLookup::Missing, IconLookup::Ready);
        }
        let Some(bytes) = self.images.svg(key) else {
            return IconLookup::Missing;
        };
        match self.raster.submit(RasterJob::Svg { key, bytes, size, fit }) {
            Submitted::Queued | Submitted::InFlight => IconLookup::Pending,
            Submitted::Unavailable(job) => {
                let RasterDone::Svg { image, .. } = raster::run(job) else {
                    unreachable!("an SVG job answers with an SVG");
                };
                self.images.set_svg_raster(key, size, fit, image.clone());
                image.map_or(IconLookup::Missing, IconLookup::Ready)
            }
        }
    }

    /// The picture `key` scaled down to `to` pixels (02 §5.2: a texture drawn below half its
    /// size aliases), made on the raster thread: `Pending` until it is there, `Missing` when it
    /// cannot be made (and always without the thread); the full-size texture is drawn meanwhile.
    pub(crate) fn downscaled_image(&mut self, key: ImageKey, to: (u32, u32)) -> IconLookup {
        if !self.raster.usable() {
            return IconLookup::Missing;
        }
        match self.images.downscaled(key, to) {
            Ok(Some(made)) => IconLookup::Ready(made),
            Ok(None) if self.raster.in_flight(&raster::PendingKey::Downscale { key, to }) => IconLookup::Pending,
            Ok(None) => IconLookup::Missing,
            Err(job) => match self.raster.submit(job) {
                Submitted::Queued | Submitted::InFlight => IconLookup::Pending,
                Submitted::Unavailable(_) => {
                    self.images.set_downscaled(key, to, None);
                    IconLookup::Missing
                }
            },
        }
    }

    /// Asks for the local time zone's offsets from UTC at the Unix times `at` (seconds), which
    /// [`Decorations::local_offset`] answers once the raster thread has read them (at once
    /// without it). A request while one is in flight is dropped: ask again after the answer.
    // The wall clock's (KIT.6).
    #[allow(dead_code)]
    pub(crate) fn request_local_offsets(&mut self, at: &[i64]) -> bool {
        match self.raster.submit(RasterJob::LocalOffsets { at: at.to_vec() }) {
            Submitted::Queued => false,
            Submitted::InFlight => false,
            Submitted::Unavailable(job) => {
                // Read here and now: answered.
                self.on_raster_done(raster::run(job));
                true
            }
        }
    }

    /// The local time zone's offset from UTC (seconds east) during the minute of `unix_s`, if it
    /// was asked for and read.
    // The wall clock's (KIT.6).
    #[allow(dead_code)]
    pub(crate) fn local_offset(&self, unix_s: i64) -> Option<i32> {
        self.local_offsets.get(&(unix_s - unix_s.rem_euclid(60))).copied()
    }

    /// `[shadows]`'s look for windows, as last set.
    #[cfg(test)]
    pub(crate) fn window_shadow_look(&self) -> ShadowLook {
        self.window_shadow
    }

    /// Sets `[shadows]`'s look for windows; whether it changed (the caller repaints).
    pub fn set_window_shadow(&mut self, look: ShadowLook) -> bool {
        let changed = self.window_shadow != look;
        self.window_shadow = look;
        changed
    }

    /// The shadow `window` casts (`[shadows] windows`, [`crate::shadows`]), for the back of its
    /// elements; `None` when the windows cast none, for a window that draws its own titlebar
    /// (and its own shadow with it) and for a maximized one.
    ///
    /// `frame_origin` is the frame's top-left corner in global logical coordinates,
    /// `output_origin` the output's, `alpha` the window's opacity (its rules'), which the shadow
    /// fades with. The shadow is the frame's box with the frame's corners, and none of it is
    /// drawn under the frame: a translucent window does not show its own shadow through itself.
    #[allow(clippy::too_many_arguments)]
    pub fn window_shadow(
        &self,
        window: &Window,
        layout: &FrameLayout,
        frame_origin: Point<i32, Logical>,
        output_origin: Point<i32, Logical>,
        scale: Scale<f64>,
        output_color: &OutputColorState,
        alpha: f32,
    ) -> Option<SkarnRenderElement> {
        if layout.titlebar_height <= 0 || crate::window::is_maximized(window) {
            return None;
        }
        let radius = layout.radius as f32;
        let style = self.window_shadow.of_window(radius)?;
        let sf = scale.x.max(0.1);
        let card = physical_rect(frame_origin - output_origin, Rectangle::from_size(layout.size), scale);
        let (geometry, shadow) = shadow_geometry(
            card,
            style.radii,
            style.blur,
            style.spread,
            style.offset,
            sf,
            None,
            Some(radius),
        )?;
        let shadow = ShadowParams {
            color: faded_premultiplied(style.color, alpha),
            ..shadow
        };
        let scale_key = (sf * 1000.0).round() as i32;
        let element = with_decoration(window, |decoration| {
            decoration.shadow_part(scale_key).element(geometry, shadow)
        });
        Some(SkarnRenderElement::Shadow(ColorManaged::new(
            element,
            ImageDescription::SDR_SRGB,
            output_color,
        )))
    }

    /// Builds the render elements of `window`'s decoration, front to back.
    ///
    /// `frame_origin` is the frame's top-left corner in global logical coordinates,
    /// `output_origin` the output's; `scale` the output scale. Textures are rasterised at the
    /// exact physical resolution (`logical * scale`, fractional scales included) with
    /// buffer scale 1 and drawn through a `src`/`size` mapping, so they land 1:1 on output
    /// pixels.
    #[allow(clippy::too_many_arguments)]
    pub fn window_elements(
        &mut self,
        renderer: &mut VulkanRenderer,
        window: &Window,
        layout: &FrameLayout,
        frame_origin: Point<i32, Logical>,
        output_origin: Point<i32, Logical>,
        scale: Scale<f64>,
        output_color: &OutputColorState,
    ) -> Vec<SkarnRenderElement> {
        // Outputs scale uniformly; the cache keys use a fixed-point copy.
        let sf = scale.x.max(0.1);
        let scale_key = (sf * 1000.0).round() as i32;
        let logical = |px: u32| -> i32 { (px as f64 / sf).ceil().max(1.0) as i32 };
        let physical_px = |logical: i32| -> u32 { (logical.max(0) as f64 * sf).round().max(1.0) as u32 };
        let active = crate::window::is_activated(window);
        let maximized = crate::window::is_maximized(window);
        let cfg = self.config.clone();
        let (background, text_color, border_color) = if active {
            (cfg.active_background, cfg.active_text, cfg.active_border)
        } else {
            (cfg.inactive_background, cfg.inactive_text, cfg.inactive_border)
        };
        let origin = frame_origin - output_origin;
        let physical_f64 = |point: Point<f64, Logical>| -> Point<f64, Physical> {
            (origin.to_f64() + point).to_physical(scale)
        };
        let physical = |rect: Rectangle<i32, Logical>| -> Rectangle<i32, Physical> { physical_rect(origin, rect, scale) };
        let clip = |rect: Rectangle<i32, Physical>, radii: [f32; 4]| -> Option<CornerClip> {
            let radii = radii.map(|radius| radius * sf as f32);
            Some(CornerClip { rect, radii }).filter(CornerClip::rounds)
        };
        let solid = |part: &SolidPart, rect: Rectangle<i32, Logical>, corner: Option<CornerClip>| -> SkarnRenderElement {
            SkarnRenderElement::Solid(
                ColorManaged::new(part.element(origin, rect, scale), ImageDescription::SDR_SRGB, output_color)
                    .with_corner(corner),
            )
        };
        let mut elements = Vec::with_capacity(12);
        let has_titlebar = layout.titlebar_height > 0;

        with_decoration(window, |deco| {
            // Title (front-most so it is never covered by the bar).
            let max_width_px = if has_titlebar && layout.title_area.size.w > 0 {
                physical_px(layout.title_area.size.w)
            } else {
                0
            };
            let title = deco.title.trim();
            if !title.is_empty() && max_width_px > 0 {
                let key = (title.to_owned(), max_width_px, text_color, scale_key, self.generation);
                let stale = deco.cached_title.as_ref().map(|cached| cached.key != key).unwrap_or(true);
                if stale {
                    let spec = self.font_spec(sf);
                    let rendered = self
                        .text_renderer()
                        .and_then(|text| text.render(title, &spec, max_width_px, text_color))
                        .map(|image| {
                            let size = Size::from((image.width as i32, image.height as i32));
                            (image.to_memory_buffer(1), size)
                        });
                    deco.cached_title = Some(CachedTitle { key, rendered });
                }
                if let Some((buffer, px)) = deco.cached_title.as_ref().and_then(|cached| cached.rendered.as_ref()) {
                    let size = Size::from((logical(px.w as u32), logical(px.h as u32)));
                    let area = layout.title_area;
                    let centred = (layout.size.w as f64 - size.w as f64) / 2.0;
                    let max_x = (area.loc.x + area.size.w - size.w).max(area.loc.x) as f64;
                    let x = centred.clamp(area.loc.x as f64, max_x).round();
                    let y = layout.titlebar.loc.y as f64 + ((layout.titlebar_height - size.h) as f64 / 2.0).round();
                    match MemoryRenderBufferRenderElement::from_buffer(
                        renderer,
                        physical_f64((x, y).into()),
                        buffer,
                        None,
                        Some(Rectangle::from_size(px.to_f64())),
                        Some(size),
                        Kind::Unspecified,
                    ) {
                        Ok(element) => elements.push(SkarnRenderElement::Texture(ColorManaged::new(
                            element,
                            ImageDescription::SDR_SRGB,
                            output_color,
                        ))),
                        Err(err) => warn!("cannot draw the title: {err}"),
                    }
                }
            }

            // Icon.
            let icon_px = if has_titlebar { physical_px(layout.icon.size.w) } else { 0 };
            let icon_key = (deco.icon_generation, icon_px, self.generation);
            let stale = deco.cached_icon.as_ref().map(|cached| cached.key != icon_key).unwrap_or(true);
            if stale {
                // Never on this thread (02 §5.3): a theme icon not looked up yet arrives from the
                // raster thread a frame or so later (its answer repaints), meanwhile the slot is
                // empty and nothing is cached, so the next frame asks again.
                let found = if has_titlebar {
                    self.icon_async(&deco.icon_source, icon_px)
                } else {
                    IconLookup::Missing
                };
                deco.cached_icon = match found {
                    IconLookup::Pending => None,
                    IconLookup::Ready(image) if !image.is_empty() => Some(CachedIcon {
                        key: icon_key,
                        buffer: Some((
                            image.to_memory_buffer(1),
                            Size::from((image.width as i32, image.height as i32)),
                        )),
                    }),
                    IconLookup::Ready(_) | IconLookup::Missing => Some(CachedIcon {
                        key: icon_key,
                        buffer: None,
                    }),
                };
            }
            if let Some((buffer, size)) = deco
                .cached_icon
                .as_ref()
                .filter(|_| has_titlebar)
                .and_then(|cached| cached.buffer.as_ref())
            {
                // `src` covers the whole texture (any resolution) and `size` is the slot: the
                // GPU scales the icon into it.
                match MemoryRenderBufferRenderElement::from_buffer(
                    renderer,
                    physical_f64(layout.icon.loc.to_f64()),
                    buffer,
                    None,
                    Some(Rectangle::from_size(size.to_f64())),
                    Some(layout.icon.size),
                    Kind::Unspecified,
                ) {
                    Ok(element) => elements.push(SkarnRenderElement::Texture(ColorManaged::new(
                        element,
                        ImageDescription::SDR_SRGB,
                        output_color,
                    ))),
                    Err(err) => warn!("cannot draw the window icon: {err}"),
                }
            }

            // Button glyphs.
            let button_px = physical_px(layout.titlebar_height);
            for (button, rect) in Button::ALL.iter().zip(layout.buttons.iter()).filter(|_| has_titlebar) {
                let glyph = self.glyph(*button, maximized && *button == Button::Maximize, button_px, sf, text_color);
                match MemoryRenderBufferRenderElement::from_buffer(
                    renderer,
                    physical_f64(rect.loc.to_f64()),
                    &glyph,
                    None,
                    Some(Rectangle::from_size((button_px as f64, button_px as f64).into())),
                    Some(rect.size),
                    Kind::Unspecified,
                ) {
                    Ok(element) => elements.push(SkarnRenderElement::Texture(ColorManaged::new(
                        element,
                        ImageDescription::SDR_SRGB,
                        output_color,
                    ))),
                    Err(err) => warn!("cannot draw a titlebar button: {err}"),
                }
            }

            // Hover highlight behind the hovered (or pressed) button.
            if let Some(button) = deco.pressed.or(deco.hover) {
                let index = Button::ALL.iter().position(|b| *b == button).unwrap_or(2);
                let rect = layout.buttons[index];
                let mut color = if button == Button::Close { cfg.close_hover } else { cfg.button_hover };
                if deco.pressed == Some(button) && deco.hover == Some(button) {
                    color = color.with_alpha(color.a.saturating_add(0x30));
                }
                deco.hover_background.update(rect.size, color.to_color32f());
                // The close button reaches the titlebar's rounded top-right corner.
                let radii = if button == Button::Close {
                    [0.0, layout.inner_radius as f32, 0.0, 0.0]
                } else {
                    [0.0; 4]
                };
                elements.push(solid(&deco.hover_background, rect, clip(physical(rect), radii)));
            }

            // The titlebar, with its top corners rounded.
            if has_titlebar {
                deco.bar.update(layout.titlebar.size, background.to_color32f());
                elements.push(solid(
                    &deco.bar,
                    layout.titlebar,
                    clip(physical(layout.titlebar), layout.titlebar_radii()),
                ));
            }

            // The border: four strips plus, when the frame is rounded, four corner patches
            // that fill the gap between the outer arc and the titlebar/client arc. All of
            // them are clipped to the frame's rounded outline.
            let frame_clip = clip(physical(Rectangle::from_size(layout.size)), layout.outer_radii());
            for (part, rect) in deco.borders.iter_mut().zip(layout.borders.iter().flatten()) {
                part.update(rect.size, border_color.to_color32f());
                elements.push(solid(part, *rect, frame_clip));
            }
            for (part, rect) in deco.patches.iter_mut().zip(layout.corner_patches.iter().flatten()) {
                part.update(rect.size, border_color.to_color32f());
                elements.push(solid(part, *rect, frame_clip));
            }
        });
        elements
    }
}

fn theme_option(config: &DecorationsConfig) -> Option<String> {
    let theme = config.icon_theme.trim();
    (!theme.is_empty()).then(|| theme.to_owned())
}

/// Copies a `wl_shm` icon buffer into an [`Image`] (premultiplied ARGB). Only the four 8-bit
/// RGB formats the compositor advertises are accepted, and only up to [`MAX_ICON_EDGE`].
pub fn image_from_shm(buffer: &WlBuffer) -> Option<Image> {
    use smithay::reexports::wayland_server::protocol::wl_shm::Format;
    let result = with_buffer_contents(buffer, |ptr, len, data: BufferData| {
        let width = u32::try_from(data.width).ok()?;
        let height = u32::try_from(data.height).ok()?;
        let stride = usize::try_from(data.stride).ok()?;
        let offset = usize::try_from(data.offset).ok()?;
        if width == 0 || height == 0 || stride < width as usize * 4 {
            return None;
        }
        if width > MAX_ICON_EDGE || height > MAX_ICON_EDGE {
            debug!(width, height, "ignoring an oversized icon buffer");
            return None;
        }
        let needed = offset.checked_add(stride.checked_mul(height as usize - 1)?)?.checked_add(width as usize * 4)?;
        if needed > len {
            return None;
        }
        // SAFETY: `ptr` points at `len` readable bytes for the duration of the closure (the
        // shm pool is mapped) and every access below was bounds-checked against `len`.
        let bytes = unsafe { std::slice::from_raw_parts(ptr, len) };
        let mut image = Image::new(width, height);
        let row_len = width as usize * 4;
        for y in 0..height as usize {
            let src = &bytes[offset + y * stride..offset + y * stride + row_len];
            let dst = &mut image.pixels[y * row_len..(y + 1) * row_len];
            match data.format {
                Format::Argb8888 => dst.copy_from_slice(src),
                Format::Xrgb8888 => {
                    dst.copy_from_slice(src);
                    for pixel in dst.chunks_exact_mut(4) {
                        pixel[3] = 255;
                    }
                }
                Format::Abgr8888 | Format::Xbgr8888 => {
                    for (d, s) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
                        d[0] = s[2];
                        d[1] = s[1];
                        d[2] = s[0];
                        d[3] = if data.format == Format::Abgr8888 { s[3] } else { 255 };
                    }
                }
                _ => return None,
            }
        }
        Some(image)
    });
    match result {
        Ok(image) => image,
        Err(err) => {
            debug!("cannot read an icon buffer: {err}");
            None
        }
    }
}

impl Skarn {
    /// The frame rectangle (global logical coordinates) and layout of `window`, or `None` for
    /// fullscreen windows and windows without a buffer (not mapped yet, or unmapped).
    pub fn window_frame(&self, window: &Window) -> Option<(Rectangle<i32, Logical>, FrameLayout)> {
        let layout = frame_layout_for(self.decorations.config(), window)?;
        let client = self.space.element_geometry(window)?;
        Some((Rectangle::new(client.loc - layout.client.loc, layout.size), layout))
    }

    /// What the pointer is over at `pos` (global logical coordinates), walking the stack
    /// front to back: for every window its surfaces (popups included) are tested first, then
    /// its frame, so a titlebar lying over a lower window's client area receives the pointer
    /// and a client surface above a frame wins over it. A fullscreen window on the output
    /// takes everything (its letterbox bars included) but its dialogs, which are drawn above
    /// it (see `crate::backend::render_elements`).
    ///
    /// The panel's bands are in the stack where the scene draws them (02 §9.1): its secure band
    /// in front of the lock surfaces while locked, the popup band in front of the overlay layer,
    /// the toasts behind it (neither over a fullscreen window: the host does not show them
    /// there), the bar behind the top layer and the wallpaper behind everything.
    pub fn pointer_target(&self, pos: Point<f64, Logical>) -> Option<PointerTarget> {
        use crate::panel::host::Band;
        use smithay::desktop::WindowSurfaceType;
        // While the session is locked only the lock surfaces (the panel's among them) are there.
        if let Some(target) = crate::lock::lock_pointer_target(self, pos) {
            return self.shell_target(Band::Secure, pos).or(target);
        }
        if let Some(target) = self.shell_target(Band::Popup, pos) {
            return Some(target);
        }
        // The overlay layer is above everything, a fullscreen window included (see
        // `crate::layer`).
        if let Some(target) = self.layer_target(&crate::layer::ABOVE[..1], pos) {
            return Some(target);
        }
        if let Some(target) = self.shell_target(Band::Toast, pos) {
            return Some(target);
        }
        if let Some(output) = self.space.output_under(pos).next() {
            if let (Some(window), Some(geometry)) =
                (crate::shell::fullscreen_window(output), self.space.output_geometry(output))
            {
                let stack: Vec<Window> = self.space.elements().cloned().collect();
                let dialogs =
                    crate::window::transient_descendants(&stack, &window, crate::window::transient_parent_window);
                if let Some(target) = dialogs
                    .iter()
                    .rev()
                    .find_map(|dialog| self.window_target(dialog, pos, Some(geometry)))
                {
                    return Some(target);
                }
                return window
                    .surface_under(pos - geometry.loc.to_f64(), WindowSurfaceType::ALL)
                    .map(|(surface, loc)| PointerTarget::Surface(surface, (loc + geometry.loc).to_f64()));
            }
        }
        // Panels and launchers are above the windows, and above Skarn's own bar.
        if let Some(target) = self.layer_target(&crate::layer::ABOVE[1..], pos) {
            return Some(target);
        }
        if let Some(target) = self.shell_target(Band::Bar, pos) {
            return Some(target);
        }
        let pointer_output = self
            .space
            .output_under(pos)
            .next()
            .and_then(|output| self.space.output_geometry(output));
        if let Some(target) = self
            .space
            .elements()
            .rev()
            .find_map(|window| self.window_target(window, pos, pointer_output))
        {
            return Some(target);
        }
        // Docks and the wallpaper, below every window; Skarn's wallpaper behind them.
        self.layer_target(&crate::layer::BELOW, pos)
            .or_else(|| self.shell_target(Band::Wallpaper, pos))
    }

    /// The panel's surface of `band` under `pos`, if one shows there and takes the pointer.
    fn shell_target(&self, band: crate::panel::host::Band, pos: Point<f64, Logical>) -> Option<PointerTarget> {
        if self.panel.host.is_empty() {
            return None;
        }
        let output = self.space.output_under(pos).next()?;
        let origin = self.space.output_geometry(output)?.loc.to_f64();
        self.panel
            .host
            .hit(band, &output.name(), pos - origin)
            .map(PointerTarget::Shell)
    }

    /// What of `window` the pointer is over at `pos`: one of its surfaces (popups included), else
    /// a part of its frame. `pointer_output` is the geometry of the output under the pointer.
    fn window_target(
        &self,
        window: &Window,
        pos: Point<f64, Logical>,
        pointer_output: Option<Rectangle<i32, Logical>>,
    ) -> Option<PointerTarget> {
        use smithay::desktop::WindowSurfaceType;
        let (Some(bbox), Some(location)) = (self.space.element_bbox(window), self.space.element_location(window))
        else {
            return None;
        };
        let render_location = location - window.geometry().loc;
        if bbox.to_f64().contains(pos) {
            if let Some((surface, loc)) = window.surface_under(pos - render_location.to_f64(), WindowSurfaceType::ALL) {
                return Some(PointerTarget::Surface(surface, (loc + render_location).to_f64()));
            }
        }
        let (frame, layout) = self.window_frame(window)?;
        let hit = layout.hit_test(pos - frame.loc.to_f64())?;
        // The invisible band outside the frame stops at the outputs the window is drawn on, as
        // it does at the edge of the screen: on a neighbouring output it would be a handle of a
        // window that is not there, or that a fullscreen window hides.
        let in_band = !frame.to_f64().contains(pos);
        (!in_band || pointer_output.is_some_and(|output| output.overlaps(frame)))
            .then(|| PointerTarget::Decoration(window.clone(), hit))
    }

    /// The decoration under `pos`, if a decoration (and not a client surface) is on top there.
    pub fn decoration_under(&self, pos: Point<f64, Logical>) -> Option<(Window, DecorationHit)> {
        match self.pointer_target(pos) {
            Some(PointerTarget::Decoration(window, hit)) => Some((window, hit)),
            _ => None,
        }
    }

    /// Re-reads the icon of `window` after a commit if it changed: the `xdg_toplevel_icon_v1`
    /// state and the sandbox for a Wayland window, the class and `_NET_WM_ICON` for an X11
    /// window, and the application id in every case. The IPC's descriptor follows
    /// ([`Skarn::ipc_icon_inputs_changed`]).
    pub fn refresh_window_icon(&mut self, window: &Window) {
        let dirty = with_decoration(window, |deco| std::mem::take(&mut deco.icon_dirty));
        if !dirty {
            return;
        }
        // The pixels were copied when the client added them (see `decor::toplevel_icon`),
        // so this only picks up the icon the last commit made current.
        let icon = window
            .toplevel()
            .and_then(|toplevel| toplevel_icon::icon_of(toplevel.wl_surface()));
        let (name, buffers) = match icon {
            Some(icon) => (icon.name.clone(), icon.images()),
            None => (None, Vec::new()),
        };
        let app_id = crate::window::app_id(window);
        let sandbox_app_id = window
            .toplevel()
            .and_then(|toplevel| smithay::reexports::wayland_server::Resource::client(toplevel.wl_surface()))
            .and_then(|client| match &client.get_data::<crate::client::ClientState>()?.role {
                crate::client::ClientRole::Sandboxed(context) => context.app_id.clone(),
                _ => None,
            });
        let x11_class = window
            .x11_surface()
            .map(|surface| (surface.class(), surface.instance()));
        // `_NET_WM_ICON` is parsed on the X11 helper's thread; premultiplied here, once per
        // change of the property.
        let x11 = match crate::window::x11_window_id(window) {
            Some(xid) => self
                .x11_icons(xid)
                .iter()
                .map(|icon| {
                    let image = icons::image_from_straight_rgba(icon.width, icon.height, &icon.rgba);
                    (icon.width.max(icon.height), Arc::new(image))
                })
                .collect(),
            None => Vec::new(),
        };
        with_decoration(window, |deco| {
            // The same X11 pixels convert to new images: keep the old ones so that the cache
            // key (and the texture) stays.
            let x11 = if deco.icon_source.x11 == x11 {
                deco.icon_source.x11.clone()
            } else {
                x11
            };
            deco.set_icon_source(IconSource {
                name,
                buffers,
                app_id,
                x11,
                sandbox_app_id,
                x11_class,
                // A titlebar without an icon has none: the mark is for where a window is told
                // by its icon alone (the opened apps add it, `panel::tasks::window_icon`).
                fallback: None,
            });
        });
        self.ipc_icon_inputs_changed(window);
    }

    /// Something behind the icon of `window` changed outside a commit (its `_NET_WM_ICON`, from
    /// the hook [`Skarn::on_window_changed`] with `ICON`): the titlebar and the IPC read it again.
    pub fn window_icon_changed(&mut self, window: &Window) {
        with_decoration(window, |deco| deco.icon_dirty = true);
        self.refresh_window_icon(window);
        self.schedule_repaint_all();
    }

    /// Every window's icon is read again (a new desktop index).
    pub fn refresh_all_window_icons(&mut self) {
        let windows: Vec<Window> = self.managed_windows().cloned().collect();
        for window in &windows {
            with_decoration(window, |deco| deco.icon_dirty = true);
            self.refresh_window_icon(window);
        }
        self.schedule_repaint_all();
    }

    /// Starts routing the kit's slow work to the `skarn-ui-raster` thread (02 §2.2, §5.3): icon
    /// lookups, SVGs, downscales and local time offsets. The thread itself starts with its first
    /// job; its answers come back through a calloop channel ([`Skarn::on_ui_raster_done`]).
    /// Called once at startup; without it everything is done where it is asked, as in the
    /// previews and the unit tests.
    pub(crate) fn enable_ui_raster(&mut self) {
        let (sender, receiver) = channel::channel();
        let inserted = self.handle.insert_source(receiver, |event, _, state: &mut Skarn| {
            if let Event::Msg(done) = event {
                state.on_ui_raster_done(done);
            }
        });
        match inserted {
            Ok(_) => self.decorations.enable_raster(Box::new(move |done| {
                // The loop is gone only when Skarn is exiting.
                let _ = sender.send(done);
            })),
            Err(err) => warn!("cannot watch the UI raster thread ({err}); icons are looked up on the main thread"),
        }
    }

    /// The raster thread answered: what was waiting for it is drawn. The titlebars and the
    /// dialogs do not know which icons they asked for, so every output is repainted (an answer
    /// comes once per icon and size, so this is rare).
    ///
    /// The local offsets come every minute, for the minute after, and are the panel clock's
    /// alone: it takes them with the panel's next flush, which draws again what shows the time
    /// on the outputs where something does, and only when the offset is another. Repainting
    /// every output for them woke each one once a minute, a fullscreen game's too.
    fn on_ui_raster_done(&mut self, done: RasterDone) {
        let offsets = matches!(done, RasterDone::LocalOffsets(_));
        if self.decorations.on_raster_done(done) {
            self.schedule_repaint_all();
        }
        if offsets {
            self.panel_host_flush();
        }
    }

    /// Applies `[decorations]` from a (re)loaded config. A reload also has the icon thread
    /// scan the desktop entries again (02 §14.3).
    pub fn apply_decorations_config(&mut self, config: &DecorationsConfig) {
        self.ipc_icons_rescan();
        if !self.decorations.set_config(config) {
            return;
        }
        info!(
            titlebar = self.decorations.config().titlebar_height,
            border = self.decorations.config().border_width,
            resize_handle = self.decorations.config().resize_handle_width,
            radius = self.decorations.config().corner_radius,
            "decorations config applied"
        );
        // Colours and radii do not change any element's size or commit counter, so the
        // damage tracker would keep the old pixels: redraw every output completely.
        let outputs: Vec<smithay::output::Output> = self.space.outputs().cloned().collect();
        for output in outputs {
            self.backend.reset_buffers(&output);
        }
        // Maximized windows are sized to the output minus the titlebar: re-issue their size.
        let maximized: Vec<Window> = self
            .space
            .elements()
            .filter(|window| crate::window::is_maximized(window))
            .cloned()
            .collect();
        for window in maximized {
            self.remaximize(&window);
        }
        self.schedule_repaint_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The defaults with a 4 px border and a 10 px radius, the geometry these tests measure.
    fn cfg() -> DecorationsConfig {
        DecorationsConfig {
            border_width: 4,
            corner_radius: 10,
            ..DecorationsConfig::default()
        }
    }

    #[test]
    fn the_defaults_are_borderless_with_a_6_px_radius() {
        let defaults = DecorationsConfig::default();
        assert_eq!((defaults.border_width, defaults.corner_radius), (0, 6));
        // Breeze Dark's header colours, as KWin paints its titlebars.
        assert_eq!(defaults.active_background, Rgba::rgb(0x29, 0x2c, 0x30));
        assert_eq!(defaults.inactive_background, Rgba::rgb(0x20, 0x23, 0x26));
    }

    #[test]
    fn layout_frames_the_client_area() {
        // Default: 30 px titlebar, 4 px border all round, 10 px outer radius.
        let layout = FrameLayout::new(&cfg(), (400, 300).into(), false, true);
        assert_eq!(layout.size, Size::from((408, 338)));
        assert_eq!(layout.client, Rectangle::new((4, 34).into(), (400, 300).into()));
        assert_eq!(layout.titlebar, Rectangle::new((4, 4).into(), (400, 30).into()));
        let [top, bottom, left, right] = layout.borders.unwrap();
        assert_eq!(top, Rectangle::new((0, 0).into(), (408, 4).into()));
        assert_eq!(bottom, Rectangle::new((0, 334).into(), (408, 4).into()));
        assert_eq!(left, Rectangle::new((0, 4).into(), (4, 330).into()));
        assert_eq!(right, Rectangle::new((404, 4).into(), (4, 330).into()));
        // The border keeps its width around the curve: patch = border + inner radius.
        assert_eq!(layout.radius, 10);
        assert_eq!(layout.inner_radius, 6);
        // The 8 px resize handle is the 4 px border plus 4 px outside it.
        assert_eq!(layout.handle_margin, 4);
        let [tl, tr, br, bl] = layout.corner_patches.unwrap();
        assert_eq!(tl, Rectangle::new((0, 0).into(), (10, 10).into()));
        assert_eq!(tr, Rectangle::new((398, 0).into(), (10, 10).into()));
        assert_eq!(br, Rectangle::new((398, 328).into(), (10, 10).into()));
        assert_eq!(bl, Rectangle::new((0, 328).into(), (10, 10).into()));
        assert_eq!(layout.titlebar_radii(), [6.0, 6.0, 0.0, 0.0]);
        assert_eq!(layout.client_radii(), [0.0, 0.0, 6.0, 6.0]);
        assert_eq!(layout.outer_radii(), [10.0; 4]);

        assert_eq!(layout.buttons[2], Rectangle::new((374, 4).into(), (30, 30).into()));
        assert_eq!(layout.buttons[0].loc.x, 314);
        assert!(layout.icon.loc.x > layout.border && layout.icon.size.w < 30);
        assert!(layout.title_area.loc.x > layout.icon.loc.x + layout.icon.size.w);
        assert!(layout.title_area.loc.x + layout.title_area.size.w <= layout.buttons[0].loc.x);

        let maximized = FrameLayout::new(&cfg(), (1920, 1050).into(), true, true);
        assert_eq!(maximized.border, 0);
        assert_eq!(maximized.handle_margin, 0, "a maximized window cannot be resized");
        assert!(maximized.borders.is_none());
        assert!(maximized.corner_patches.is_none(), "no border, no gap to fill");
        // Square, so the client buffer can still go straight onto a plane.
        assert_eq!(maximized.radius, 0);
        assert_eq!(maximized.inner_radius, 0);
        assert_eq!(maximized.client_radii(), [0.0; 4]);
        assert_eq!(maximized.titlebar_radii(), [0.0; 4]);
        assert_eq!(maximized.size, Size::from((1920, 1080)));
        assert_eq!(maximized.client, Rectangle::new((0, 30).into(), (1920, 1050).into()));
        assert_eq!(client_size_for_frame(&cfg(), (1920, 1080).into(), true), Size::from((1920, 1050)));
        assert_eq!(client_size_for_frame(&cfg(), (408, 338).into(), false), Size::from((400, 300)));
        assert_eq!(
            frame_rect(&cfg(), Rectangle::new((100, 100).into(), (400, 300).into()), false),
            Rectangle::new((96, 66).into(), (408, 338).into())
        );

        // A square frame has no patches and no inner rounding.
        let square = FrameLayout::new(
            &DecorationsConfig {
                corner_radius: 0,
                ..cfg()
            },
            (400, 300).into(),
            false,
            true,
        );
        assert!(square.corner_patches.is_none());
        assert_eq!(square.titlebar_radii(), [0.0; 4]);
    }

    #[test]
    fn a_self_decorated_window_keeps_only_the_border() {
        let layout = FrameLayout::new(&cfg(), (400, 300).into(), false, false);
        assert_eq!(layout.titlebar_height, 0);
        assert_eq!(layout.size, Size::from((408, 308)));
        assert_eq!(layout.client, Rectangle::new((4, 4).into(), (400, 300).into()));
        // Rounded like any other frame: the border curves around the client instead of
        // squaring off around its rounded corners.
        assert_eq!(layout.radius, cfg().corner_radius);
        assert_eq!(layout.client_radii(), [layout.inner_radius as f32; 4]);
        assert!(layout.corner_patches.is_some(), "the border wraps all four corners");
        assert!(layout.borders.is_some(), "the border is what makes it resizable");
        // The border resizes; there is no titlebar to drag and no buttons to press.
        assert_eq!(
            layout.hit_test((200.0, 1.0).into()),
            Some(DecorationHit::Resize(ResizeEdge::TOP))
        );
        assert_eq!(layout.hit_test((200.0, 150.0).into()), None);
        assert_eq!(layout.button_at((404.0, 2.0).into()), None);
    }

    #[test]
    fn hit_testing() {
        // Frame 408x338: border band of 4 px, titlebar at y 4..34, client at (4,34)-(404,334),
        // and the resize handle 4 px further out, invisible.
        let layout = FrameLayout::new(&cfg(), (400, 300).into(), false, true);
        let hit = |x: f64, y: f64| layout.hit_test((x, y).into());
        assert_eq!(hit(-4.5, 100.0), None, "beyond the resize handle");
        assert_eq!(hit(200.0, 342.0), None, "beyond the resize handle");
        assert_eq!(hit(-4.0, 100.0), Some(DecorationHit::Resize(ResizeEdge::LEFT)));
        assert_eq!(hit(-1.0, 10.0), Some(DecorationHit::Resize(ResizeEdge::TOP_LEFT)));
        assert_eq!(hit(200.0, -3.0), Some(DecorationHit::Resize(ResizeEdge::TOP)));
        assert_eq!(hit(411.0, 200.0), Some(DecorationHit::Resize(ResizeEdge::RIGHT)));
        assert_eq!(hit(200.0, 341.0), Some(DecorationHit::Resize(ResizeEdge::BOTTOM)));
        assert_eq!(hit(-3.0, 341.0), Some(DecorationHit::Resize(ResizeEdge::BOTTOM_LEFT)));
        assert_eq!(hit(390.0, -2.0), Some(DecorationHit::Resize(ResizeEdge::TOP)), "above the close button");
        assert_eq!(hit(200.0, 100.0), None, "inside the client area");
        assert_eq!(hit(200.0, 15.0), Some(DecorationHit::Titlebar));
        assert_eq!(hit(200.0, 1.0), Some(DecorationHit::Resize(ResizeEdge::TOP)));
        assert_eq!(hit(1.0, 100.0), Some(DecorationHit::Resize(ResizeEdge::LEFT)));
        assert_eq!(hit(406.0, 100.0), Some(DecorationHit::Resize(ResizeEdge::RIGHT)));
        assert_eq!(hit(200.0, 336.0), Some(DecorationHit::Resize(ResizeEdge::BOTTOM)));
        assert_eq!(hit(2.0, 2.0), Some(DecorationHit::Resize(ResizeEdge::TOP_LEFT)));
        assert_eq!(hit(406.0, 336.0), Some(DecorationHit::Resize(ResizeEdge::BOTTOM_RIGHT)));
        assert_eq!(hit(2.0, 336.0), Some(DecorationHit::Resize(ResizeEdge::BOTTOM_LEFT)));
        // The corner zone follows the border band, so the buttons stay fully clickable.
        assert_eq!(hit(390.0, 15.0), Some(DecorationHit::Button(Button::Close)));
        assert_eq!(hit(360.0, 15.0), Some(DecorationHit::Button(Button::Maximize)));
        assert_eq!(hit(330.0, 15.0), Some(DecorationHit::Button(Button::Minimize)));
        assert_eq!(hit(402.0, 15.0), Some(DecorationHit::Button(Button::Close)));
        assert_eq!(hit(407.0, 1.0), Some(DecorationHit::Resize(ResizeEdge::TOP_RIGHT)));
        // Past the 12 px corner zone the right edge resizes horizontally only.
        assert_eq!(hit(407.0, 15.0), Some(DecorationHit::Resize(ResizeEdge::RIGHT)));
        assert_eq!(hit(407.0, 200.0), Some(DecorationHit::Resize(ResizeEdge::RIGHT)));

        let maximized = FrameLayout::new(&cfg(), (1920, 1050).into(), true, true);
        assert_eq!(maximized.hit_test((0.5, 0.5).into()), Some(DecorationHit::Titlebar));
        assert_eq!(maximized.hit_test((1919.0, 10.0).into()), Some(DecorationHit::Button(Button::Close)));
        assert_eq!(maximized.hit_test((10.0, 1079.0).into()), None);
        // Nothing outside a maximized frame: that is the next output, or nothing at all.
        assert_eq!(maximized.hit_test((-1.0, 500.0).into()), None);
        assert_eq!(maximized.hit_test((1920.0, 500.0).into()), None);

        // Without an invisible band only the border resizes, as it did before there was one.
        let border_only = FrameLayout::new(
            &DecorationsConfig {
                resize_handle_width: 0,
                ..cfg()
            },
            (400, 300).into(),
            false,
            true,
        );
        assert_eq!(border_only.handle_margin, 0);
        assert_eq!(border_only.hit_test((-1.0, 10.0).into()), None);
        assert_eq!(border_only.hit_test((1.0, 100.0).into()), Some(DecorationHit::Resize(ResizeEdge::LEFT)));
        // A border wider than the handle is all handle, and nothing lies outside it.
        let wide_border = FrameLayout::new(
            &DecorationsConfig {
                border_width: 12,
                ..cfg()
            },
            (400, 300).into(),
            false,
            true,
        );
        assert_eq!(wide_border.handle_margin, 0);
        assert_eq!(wide_border.hit_test((-1.0, 100.0).into()), None);
        assert_eq!(wide_border.hit_test((11.0, 100.0).into()), Some(DecorationHit::Resize(ResizeEdge::LEFT)));
    }

    #[test]
    fn without_a_border_the_resize_handle_is_invisible() {
        let config = DecorationsConfig {
            border_width: 0,
            ..cfg()
        };
        // A titlebar and nothing else visible: the whole 8 px handle lies outside the frame.
        let layout = FrameLayout::new(&config, (400, 300).into(), false, true);
        assert_eq!(layout.border, 0);
        assert_eq!(layout.handle_margin, 8);
        assert_eq!(layout.size, Size::from((400, 330)));
        assert_eq!(layout.client, Rectangle::new((0, 30).into(), (400, 300).into()));
        assert!(layout.borders.is_none() && layout.corner_patches.is_none(), "nothing is drawn for it");
        let hit = |x: f64, y: f64| layout.hit_test((x, y).into());
        assert_eq!(hit(-8.0, 100.0), Some(DecorationHit::Resize(ResizeEdge::LEFT)));
        assert_eq!(hit(-8.5, 100.0), None);
        assert_eq!(hit(400.0, 100.0), Some(DecorationHit::Resize(ResizeEdge::RIGHT)));
        assert_eq!(hit(407.9, 100.0), Some(DecorationHit::Resize(ResizeEdge::RIGHT)));
        assert_eq!(hit(408.0, 100.0), None);
        assert_eq!(hit(200.0, 330.0), Some(DecorationHit::Resize(ResizeEdge::BOTTOM)));
        assert_eq!(hit(200.0, -1.0), Some(DecorationHit::Resize(ResizeEdge::TOP)));
        assert_eq!(hit(-2.0, -2.0), Some(DecorationHit::Resize(ResizeEdge::TOP_LEFT)));
        assert_eq!(hit(405.0, 335.0), Some(DecorationHit::Resize(ResizeEdge::BOTTOM_RIGHT)));
        // The titlebar still moves the window and its buttons reach its edge.
        assert_eq!(hit(0.0, 15.0), Some(DecorationHit::Titlebar));
        assert_eq!(hit(200.0, 0.0), Some(DecorationHit::Titlebar));
        assert_eq!(hit(399.5, 0.0), Some(DecorationHit::Button(Button::Close)));
        assert_eq!(hit(200.0, 100.0), None, "inside the client area");

        // A self-decorated window gets an empty frame: the client at the origin, nothing
        // drawn, its corners clipped to the configured radius, and only the invisible handle
        // around it.
        let bare = FrameLayout::new(&config, (400, 300).into(), false, false);
        assert_eq!(bare.size, Size::from((400, 300)));
        assert_eq!(bare.client, Rectangle::from_size((400, 300).into()));
        assert!(bare.borders.is_none() && bare.corner_patches.is_none());
        assert_eq!(bare.radius, 10);
        assert_eq!(bare.client_radii(), [10.0; 4]);
        assert_eq!(bare.handle_margin, 8);
        let hit = |x: f64, y: f64| bare.hit_test((x, y).into());
        assert_eq!(hit(-1.0, 150.0), Some(DecorationHit::Resize(ResizeEdge::LEFT)));
        assert_eq!(hit(200.0, -1.0), Some(DecorationHit::Resize(ResizeEdge::TOP)));
        assert_eq!(hit(405.0, 305.0), Some(DecorationHit::Resize(ResizeEdge::BOTTOM_RIGHT)));
        assert_eq!(hit(0.0, 0.0), None, "the client's own pixels stay the client's");
        assert_eq!(hit(399.5, 299.5), None);
        assert_eq!(bare.button_at((399.0, 1.0).into()), None);

        // Maximized, there is nothing at all around it.
        let maximized = FrameLayout::new(&config, (1920, 1080).into(), true, false);
        assert_eq!(maximized.handle_margin, 0);
        assert_eq!(maximized.hit_test((-1.0, 500.0).into()), None);
    }

    #[test]
    fn config_is_sanitised() {
        let mut config = cfg();
        config.titlebar_height = -5;
        config.border_width = 1000;
        config.font_size = f32::NAN;
        config.corner_radius = 500;
        config.resize_handle_width = -3;
        let layout = FrameLayout::new(&config, (10, 10).into(), false, true);
        assert_eq!(layout.titlebar_height, 12);
        assert_eq!(layout.border, 64);
        assert_eq!(layout.handle_margin, 0);
        assert_eq!(config.sanitised().resize_handle_width, 0);
        config.resize_handle_width = 1000;
        assert_eq!(config.sanitised().resize_handle_width, 64);
        assert_eq!(config.sanitised().font_size, 13.0);
        // The radius never exceeds half the frame.
        assert_eq!(layout.size, Size::from((138, 150)));
        assert_eq!(layout.radius, 64);
        assert!(layout.radius <= layout.size.w.min(layout.size.h) / 2);
        let tiny = FrameLayout::new(&cfg(), (0, 0).into(), false, true);
        assert_eq!(tiny.client.size, Size::from((1, 1)));
    }

    /// Contract A4: the titlebars' and the panel's defaults are Breeze Dark's.
    const BREEZE_DARK: [(&str, &str); 23] = [
        ("active_background", "#292c30"),
        ("active_text", "#fcfcfc"),
        ("inactive_background", "#202326"),
        ("inactive_text", "#a1a9b1"),
        ("button_hover", "#ffffff28"),
        ("close_hover", "#da4453"),
        ("active_border", "#3daee9"),
        ("inactive_border", "#202326"),
        ("accent", "#3daee9"),
        ("panel_background", "#202326f0"),
        ("panel_popup_background", "#202326f5"),
        ("panel_card", "#ffffff0d"),
        ("panel_card_hover", "#ffffff1a"),
        ("panel_card_active", "#3daee940"),
        ("panel_border", "#ffffff14"),
        ("panel_divider", "#ffffff1a"),
        ("panel_text", "#fcfcfc"),
        ("panel_subtext", "#a1a9b1"),
        ("panel_on_accent", "#1b1e20"),
        ("panel_negative", "#da4453"),
        ("panel_neutral", "#f67400"),
        ("panel_positive", "#27ae60"),
        ("panel_desktop", "#1b1e20"),
    ];

    #[test]
    fn the_default_colours_are_breeze_dark() {
        let json = serde_json::to_value(DecorationsConfig::default()).unwrap();
        for (key, colour) in BREEZE_DARK {
            let written = Rgba::parse(json[key].as_str().unwrap()).unwrap();
            assert_eq!(written, Rgba::parse(colour).unwrap(), "{key}");
        }
        let described = DecorationsConfig::default().describe_colours();
        let expected: Vec<String> = BREEZE_DARK.iter().map(|(key, colour)| format!("{key}={colour}")).collect();
        assert_eq!(described, expected.join(" "));
    }

    #[test]
    fn a_cold_icon_arrives_through_the_raster_thread() {
        use std::{sync::mpsc, time::Duration};

        // A made-up theme directory with one 256 px icon, and a desktop entry naming it.
        let dir = std::env::temp_dir().join(format!("skarn-kit-icons-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let theme = dir.join("icons/hicolor/256x256/apps");
        std::fs::create_dir_all(&theme).unwrap();
        let path = theme.join("skarn-kit-test.png");
        let mut png = Vec::new();
        let mut encoder = png::Encoder::new(&mut png, 256, 256);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer
            .write_image_data(&[0x20, 0x40, 0x80, 0xff].repeat(256 * 256))
            .unwrap();
        writer.finish().unwrap();
        std::fs::write(&path, png).unwrap();
        let apps = dir.join("applications");
        std::fs::create_dir_all(&apps).unwrap();
        let entry = format!(
            "[Desktop Entry]\nType=Application\nName=Kit test\nExec=true\nIcon={}\n",
            path.display()
        );
        std::fs::write(apps.join("skarn-kit-test.desktop"), entry).unwrap();

        // A theme is named, so nothing asks gsettings for one.
        let config = DecorationsConfig {
            icon_theme: "hicolor".into(),
            ..DecorationsConfig::default()
        };
        let mut deco = Decorations::new(&config);
        deco.set_icon_index(Arc::new(icons::DesktopIndex::scan(&[apps])));
        let (sender, answers) = mpsc::channel();
        deco.enable_raster(Box::new(move |done| {
            let _ = sender.send(done);
        }));
        let source = IconSource {
            app_id: "skarn-kit-test".into(),
            ..IconSource::default()
        };
        assert!(matches!(deco.icon_async(&source, 48), IconLookup::Pending));
        assert!(
            matches!(deco.icon_async(&source, 48), IconLookup::Pending),
            "still pending"
        );
        let done = answers
            .recv_timeout(Duration::from_secs(20))
            .expect("the raster thread answers");
        assert!(
            answers.recv_timeout(Duration::from_millis(200)).is_err(),
            "asked for once however often it was looked up"
        );
        assert!(deco.on_raster_done(done), "the answer repaints");
        let IconLookup::Ready(image) = deco.icon_async(&source, 48) else {
            panic!("the icon is in the cache now");
        };
        assert_eq!((image.width, image.height), (48, 48), "scaled down on the thread");
        assert_eq!(
            &image.pixels[..4],
            &[0x80, 0x40, 0x20, 0xff],
            "premultiplied B, G, R, A"
        );
        // The file was read on the raster thread, and only there: never on the thread that asked.
        assert_eq!(
            icons::loads::threads_of(&path),
            vec![Some(crate::ui::kit::raster::THREAD_NAME.to_owned())]
        );

        // A config change drops the icon cache: an answer for the old one is thrown away.
        deco.set_config(&DecorationsConfig {
            icon_theme: "Adwaita".into(),
            ..config
        });
        let late = RasterDone::Icon {
            name: path.display().to_string(),
            px: 48,
            epoch: 0,
            image: None,
        };
        assert!(!deco.on_raster_done(late));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A window nothing gives an icon has none on its titlebar, and the mark of its protocol
    /// where one was asked for (the opened apps), looked up where it is asked without the raster
    /// thread and on that thread with it. An icon of its own comes first.
    #[test]
    fn a_window_without_an_icon_shows_its_protocols_mark_where_asked() {
        use std::{sync::mpsc, time::Duration};

        use icons::ProtocolIcon;

        let config = DecorationsConfig {
            icon_theme: "hicolor".into(),
            ..DecorationsConfig::default()
        };
        let bare = IconSource {
            app_id: "net.example.no-such-application".into(),
            ..IconSource::default()
        };
        let marked = |mark| IconSource {
            fallback: Some(mark),
            ..bare.clone()
        };
        let mut deco = Decorations::new(&config);
        deco.set_icon_index(Arc::new(icons::DesktopIndex::scan(&[])));
        assert!(deco.icon(&bare, 24).is_none(), "no icon, and none asked for in its place");
        let wayland = deco.icon(&marked(ProtocolIcon::Wayland), 24).expect("Wayland's mark");
        let x11 = deco.icon(&marked(ProtocolIcon::X11), 24).expect("X11's mark");
        assert!(!wayland.is_empty() && !x11.is_empty());
        assert_ne!(wayland.pixels, x11.pixels);
        let own = Arc::new(Image::new(24, 24));
        let with_own = IconSource {
            buffers: vec![(24, own.clone())],
            ..marked(ProtocolIcon::Wayland)
        };
        assert!(Arc::ptr_eq(&deco.icon(&with_own, 24).expect("its own icon"), &own));

        // With the raster thread: asked for once, and there when the thread answered.
        let mut deco = Decorations::new(&config);
        deco.set_icon_index(Arc::new(icons::DesktopIndex::scan(&[])));
        let (sender, answers) = mpsc::channel();
        deco.enable_raster(Box::new(move |done| {
            let _ = sender.send(done);
        }));
        assert!(matches!(deco.icon_async(&bare, 24), IconLookup::Missing));
        let source = marked(ProtocolIcon::X11);
        assert!(matches!(deco.icon_async(&source, 24), IconLookup::Pending));
        assert!(matches!(deco.icon_async(&source, 24), IconLookup::Pending), "still pending");
        let done = answers
            .recv_timeout(Duration::from_secs(20))
            .expect("the raster thread answers");
        assert!(deco.on_raster_done(done), "the answer repaints");
        let IconLookup::Ready(image) = deco.icon_async(&source, 24) else {
            panic!("the mark is in the cache now");
        };
        assert_eq!(image.pixels, x11.pixels, "the same picture either way");
        assert!(matches!(deco.icon_async(&with_own, 24), IconLookup::Ready(image) if Arc::ptr_eq(&image, &own)));
    }

    #[test]
    fn local_offsets_are_read_where_asked_without_the_thread() {
        let mut deco = Decorations::new(&DecorationsConfig {
            icon_theme: "hicolor".into(),
            ..DecorationsConfig::default()
        });
        // 1 699 999 980 is a minute's first second.
        assert_eq!(deco.local_offset(1_699_999_990), None);
        assert!(deco.request_local_offsets(&[1_699_999_990]));
        let offset = deco.local_offset(1_699_999_980).expect("the minute is known");
        assert_eq!(deco.local_offset(1_700_000_039), Some(offset), "the whole minute");
        assert_eq!(deco.local_offset(1_700_000_040), None);
    }

    #[test]
    fn families_follow_the_config_and_the_fonts_are_never_waited_for() {
        let mut deco = Decorations::new(&DecorationsConfig {
            font: " Noto Sans ".into(),
            ..DecorationsConfig::default()
        });
        assert_eq!(deco.family_name(FontFamily::Ui).as_deref(), Some("Noto Sans"));
        assert_eq!(
            deco.family_name(FontFamily::Panel).as_deref(),
            Some("JetBrainsMono Nerd Font")
        );
        let panel = deco.family_name(FontFamily::Panel);
        assert_eq!(deco.family_name(FontFamily::Glyphs), panel);
        let generation = deco.generation();
        assert!(!deco.set_panel_font("JetBrainsMono Nerd Font "), "unchanged");
        assert!(deco.set_panel_font(""));
        assert_eq!(deco.generation(), generation + 1, "texts in the old family are stale");
        assert_eq!(deco.family_name(FontFamily::Panel).as_deref(), Some("monospace"));
        let plain = Decorations::new(&DecorationsConfig::default());
        assert_eq!(plain.family_name(FontFamily::Ui), None);

        // The loader pings its source when it is done; `text_ready` never waits for it.
        let source = deco.take_fonts_loaded().expect("a wakeup for the fonts");
        assert!(deco.take_fonts_loaded().is_none(), "taken once");
        let mut event_loop: smithay::reexports::calloop::EventLoop<bool> =
            smithay::reexports::calloop::EventLoop::try_new().unwrap();
        event_loop
            .handle()
            .insert_source(source, |(), _, pinged| *pinged = true)
            .unwrap();
        let mut pinged = false;
        let started = Instant::now();
        while !pinged && started.elapsed() < std::time::Duration::from_secs(60) {
            // Only asks; the loop's own wait is what blocks here.
            let _ = deco.text_ready();
            event_loop
                .dispatch(std::time::Duration::from_millis(100), &mut pinged)
                .unwrap();
        }
        assert!(pinged, "the loader pinged");
        // The thread may still be returning after its ping.
        while !deco.text_ready() && started.elapsed() < std::time::Duration::from_secs(60) {
            std::thread::yield_now();
        }
        assert!(deco.text_ready());
    }

    #[test]
    fn an_empty_colour_keeps_its_default_and_a_set_one_is_kept_with_its_alpha() {
        for (key, _) in BREEZE_DARK {
            let config = crate::config::parse(&format!("[decorations]\n{key} = \"\"\n")).unwrap();
            assert_eq!(config.decorations, DecorationsConfig::default(), "{key}");
            let config = crate::config::parse(&format!("[decorations]\n{key} = \"#12345678\"\n")).unwrap();
            let json = serde_json::to_value(&config.decorations).unwrap();
            assert_eq!(json[key], "#12345678", "{key}");
        }
        let err = crate::config::parse("[decorations]\npanel_text = \"white\"\n").unwrap_err();
        assert!(err.starts_with("line 2, column 14"), "{err}");
    }
}
