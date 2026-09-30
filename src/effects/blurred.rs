//! The decision: does this surface get a backdrop, and where (contract §4.5, §6.1, §7.1).
//!
//! [`blur_spec`] is the policy, a pure function of what a rule said ([`Resolved`]), what the client
//! asked for ([`ClientBlur`]) and `[blur]`: nothing else decides whether a surface is blurred.
//! [`shape_of`] turns the wanted part into the rectangles of the list. [`BlurScene`] is what a list
//! builder holds while it assembles a list: it asks the policy for each window and layer surface,
//! applies the visibility rule (a surface that is opaque over its whole shape gets no backdrop: it
//! could not show) and hands back the element to put behind the surface's own.
//!
//! The policy, for a surface the list builder offers (the roots of toplevels and layer surfaces):
//!
//! | rule `blur`    | `[blur] enabled = false` | no client request             | a client request                      |
//! |----------------|--------------------------|-------------------------------|---------------------------------------|
//! | unset          | none                     | none                          | its region if `client_requests`       |
//! | `true`         | none                     | the whole geometry            | the whole geometry (the rule wins)    |
//! | `"client"`     | none                     | none                          | its region, even if `client_requests` is off |
//! | `false`        | none                     | none                          | none (denied)                         |

use smithay::{
    backend::renderer::element::{Element, Id},
    desktop::{LayerSurface, Window, WindowSurface},
    utils::{Logical, Physical, Point, Rectangle, Scale},
    wayland::seat::WaylandFocus,
};
use tracing::debug;

use super::{
    backdrop::{BackdropRequest, MAX_SHAPE_RECTS},
    client::{client_blur, ClientBlur},
    config::BlurConfig,
    context::{BlurContext, ListSpec},
    rules::{BlurMode, BlurParams, Resolved},
};
use crate::{backend::render_elements::SkarnRenderElement, decor::physical_rect, render::CornerClip};

/// Where a blur that stands came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlurSource {
    /// A rule said `blur = true`.
    Rule,
    /// The client asked and the policy lets it through.
    Client,
}

/// The part of a surface to blur, in the surface's own coordinates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Wanted {
    /// Its whole geometry.
    Whole,
    /// The client's rectangles (clipped to the geometry when the shape is made).
    Rects(Vec<Rectangle<i32, Logical>>),
}

/// What [`blur_spec`] decided: how and what to blur.
#[derive(Clone, Debug, PartialEq)]
pub struct BlurSpec {
    /// Every blur parameter of the surface: the rule's fields over `[blur]`'s.
    pub params: BlurParams,
    pub wanted: Wanted,
    pub source: BlurSource,
}

/// The decision (see the module documentation): rule, client request and `[blur]` in, the surface's
/// blur out; `None` when it is not blurred.
pub fn blur_spec(resolved: &Resolved, client: Option<&ClientBlur>, global: &BlurConfig) -> Option<BlurSpec> {
    if !global.enabled {
        return None;
    }
    let params = resolved.look.over(global);
    let from_client = |client: &ClientBlur| BlurSpec {
        params,
        wanted: match &client.shape {
            super::client::BlurShape::Whole => Wanted::Whole,
            super::client::BlurShape::Rects(rects) => Wanted::Rects(rects.clone()),
        },
        source: BlurSource::Client,
    };
    match resolved.blur {
        BlurMode::Off => None,
        BlurMode::On => Some(BlurSpec {
            params,
            wanted: Wanted::Whole,
            source: BlurSource::Rule,
        }),
        BlurMode::Client => client.map(from_client),
        BlurMode::Default => client.filter(|_| global.client_requests).map(from_client),
    }
}

/// Whether a blur stands because the client asked for it (the IPC's `effects.blur = "client"`).
pub fn client_blur_stands(resolved: &Resolved, client: Option<&ClientBlur>, global: &BlurConfig) -> bool {
    blur_spec(resolved, client, global).is_some_and(|spec| spec.source == BlurSource::Client)
}

/// The rectangles of the list a surface's blur covers: `wanted` in a surface whose origin is at
/// `origin` (logical, in the list's space), clipped to the surface's `geometry` and to the `output`
/// (both physical), converted with the decoration's rounding so that neighbouring parts share an
/// edge. More than [`MAX_SHAPE_RECTS`] pieces are replaced by their bounding box.
pub fn shape_of(
    wanted: &Wanted,
    origin: Point<i32, Logical>,
    geometry: Rectangle<i32, Physical>,
    scale: Scale<f64>,
    output: Rectangle<i32, Physical>,
) -> Vec<Rectangle<i32, Physical>> {
    let Some(limit) = geometry.intersection(output).filter(|rect| !rect.is_empty()) else {
        return Vec::new();
    };
    let mut shape: Vec<Rectangle<i32, Physical>> = match wanted {
        Wanted::Whole => vec![limit],
        Wanted::Rects(rects) => rects
            .iter()
            .filter_map(|rect| physical_rect(origin, *rect, scale).intersection(limit))
            .filter(|rect| !rect.is_empty())
            .collect(),
    };
    if shape.len() > MAX_SHAPE_RECTS {
        let hull = shape.iter().copied().reduce(Rectangle::merge).unwrap_or_default();
        shape = vec![hull];
    }
    shape
}

/// The area the `elements` (of one surface: its tree, its popups) draw opaquely, in the list's space.
pub fn opaque_area(elements: &[SkarnRenderElement], scale: Scale<f64>) -> Vec<Rectangle<i32, Physical>> {
    let mut area = Vec::new();
    for element in elements {
        // Smithay reports no opaque region for a translucent element; the alpha is the truth either way.
        if element.alpha() < 1.0 {
            continue;
        }
        let origin = element.geometry(scale).loc;
        area.extend(
            element
                .opaque_regions(scale)
                .into_iter()
                .map(|rect| Rectangle::new(rect.loc + origin, rect.size)),
        );
    }
    area
}

/// Whether `opaque` covers all of `shape`: a backdrop behind it could not show.
pub fn covered(shape: &[Rectangle<i32, Physical>], opaque: &[Rectangle<i32, Physical>]) -> bool {
    Rectangle::subtract_rects_many(shape.iter().copied(), opaque.iter().copied())
        .iter()
        .all(|rect| rect.is_empty())
}

/// Where a window's surface and geometry are, for the shape of its backdrop.
#[derive(Clone, Copy, Debug)]
pub struct WindowPlace {
    /// The surface's origin in the list's space (logical): where the client's coordinates start.
    pub origin: Point<i32, Logical>,
    /// The window's geometry (the client area without its own shadows) in the list's space.
    pub geometry: Rectangle<i32, Physical>,
    /// The rounded rectangle of a server-decorated window's client area, if it has one.
    pub client_clip: Option<CornerClip>,
}

/// The blurred part of a list being built: the context that keeps the backdrops and what the
/// policy needs. Every list builder of the display holds one (or none, for a list that blurs
/// nothing: a window capture, the fullscreen and the lock branches ask for nothing).
pub struct BlurScene<'a> {
    context: &'a mut BlurContext,
    config: &'a BlurConfig,
    scale: Scale<f64>,
    output: Rectangle<i32, Physical>,
}

impl<'a> BlurScene<'a> {
    /// Starts a list for `spec` over `context`, under `[blur]` as `config` has it.
    pub fn new(context: &'a mut BlurContext, config: &'a BlurConfig, spec: ListSpec) -> BlurScene<'a> {
        context.begin(spec);
        BlurScene {
            context,
            config,
            scale: spec.scale,
            output: Rectangle::from_size(spec.size),
        }
    }

    /// A backdrop for a surface of the compositor's own (a panel surface, [`crate::panel`]): `request`
    /// as the list builder made it, `corner` rounding it when it is a single rectangle. Nothing is
    /// decided here: the caller asked, the limits may refuse. The element goes in front of what it
    /// blurs, which is everything after it in the list.
    #[allow(dead_code)] // The panel host asks for its surfaces' backdrops through these three (EFX.10).
    pub fn request(&mut self, request: BackdropRequest, corner: Option<CornerClip>) -> Option<SkarnRenderElement> {
        self.context.element(request, corner)
    }

    /// The scale and the size of the list this scene was begun for.
    #[allow(dead_code)]
    pub fn list(&self) -> (Scale<f64>, Rectangle<i32, Physical>) {
        (self.scale, self.output)
    }

    /// The global `[blur]`: the look a surface without a rule gets, and whether there is a blur at all.
    #[allow(dead_code)]
    pub fn config(&self) -> &BlurConfig {
        self.config
    }

    /// The backdrop for `window`, to go behind the surface elements `surface_elements` it was just
    /// given (and, in the list, after its decoration); `None` when the window is not blurred or
    /// the blur could not show.
    pub fn window(
        &mut self,
        window: &Window,
        place: &WindowPlace,
        surface_elements: &[SkarnRenderElement],
    ) -> Option<SkarnRenderElement> {
        let resolved = super::window::resolved(window);
        // Only a Wayland toplevel can ask; an X11 window is blurred by its rules alone.
        let (surface, client) = match window.underlying_surface() {
            WindowSurface::Wayland(toplevel) => {
                (Some(toplevel.wl_surface().clone()), client_blur(toplevel.wl_surface()))
            }
            WindowSurface::X11(_) => (window.wl_surface().map(|surface| surface.into_owned()), None),
        };
        let spec = blur_spec(&resolved, client.as_ref(), self.config)?;
        let owner = Id::from_wayland_resource(&surface?);
        self.backdrop(
            owner,
            spec,
            place.origin,
            place.geometry,
            place.client_clip,
            surface_elements,
        )
    }

    /// The backdrop for the layer surface `layer` whose geometry in the list is `geometry`
    /// (logical), to go behind its surface elements.
    pub fn layer(
        &mut self,
        layer: &LayerSurface,
        geometry: Rectangle<i32, Logical>,
        surface_elements: &[SkarnRenderElement],
    ) -> Option<SkarnRenderElement> {
        let resolved = super::layer::resolved(layer);
        let client = client_blur(layer.wl_surface());
        let spec = blur_spec(&resolved, client.as_ref(), self.config)?;
        let owner = Id::from_wayland_resource(layer.wl_surface());
        let geometry_px = physical_rect(Point::default(), geometry, self.scale);
        self.backdrop(owner, spec, geometry.loc, geometry_px, None, surface_elements)
    }

    /// The common part: shape, visibility, corners, the element.
    fn backdrop(
        &mut self,
        owner: Id,
        spec: BlurSpec,
        origin: Point<i32, Logical>,
        geometry: Rectangle<i32, Physical>,
        client_clip: Option<CornerClip>,
        surface_elements: &[SkarnRenderElement],
    ) -> Option<SkarnRenderElement> {
        let shape = shape_of(&spec.wanted, origin, geometry, self.scale, self.output);
        if shape.is_empty() {
            return None;
        }
        if covered(&shape, &opaque_area(surface_elements, self.scale)) {
            debug!("blur requested for a surface that is opaque over its whole shape: no backdrop");
            return None;
        }
        // A single rectangle that is the whole geometry can be rounded: by the rule, else like the
        // decoration's client area.
        let corner = (shape.len() == 1 && shape[0] == geometry)
            .then(|| match spec.params.radius {
                Some(radius) => Some(CornerClip::uniform(geometry, radius * self.scale.x as f32)),
                None => client_clip.filter(|clip| clip.rect == geometry),
            })
            .flatten();
        let request = BackdropRequest {
            owner,
            shape,
            params: spec.params,
            alpha: 1.0,
        };
        self.context.element(request, corner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::effects::client::{BlurShape, BlurSource as ClientSource};
    use crate::effects::rules::BlurOverrides;

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Logical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    fn prect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Physical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    fn resolved(mode: BlurMode) -> Resolved {
        Resolved {
            blur: mode,
            ..Resolved::NONE
        }
    }

    fn asks(shape: BlurShape, source: ClientSource) -> ClientBlur {
        ClientBlur::new(shape, source).expect("a request")
    }

    fn config(enabled: bool, client_requests: bool) -> BlurConfig {
        BlurConfig {
            enabled,
            client_requests,
            ..BlurConfig::default()
        }
    }

    #[test]
    fn the_policy_table() {
        let region = asks(BlurShape::Rects(vec![rect(0, 0, 10, 10)]), ClientSource::Ext);
        let on = config(true, true);
        let no_requests = config(true, false);
        let disabled = config(false, true);
        let wants = |mode, client: Option<&ClientBlur>, global: &BlurConfig| blur_spec(&resolved(mode), client, global);

        // Unset: only a client's request, only while `client_requests`.
        assert!(wants(BlurMode::Default, None, &on).is_none());
        let spec = wants(BlurMode::Default, Some(&region), &on).unwrap();
        assert_eq!(
            (spec.source, spec.wanted),
            (BlurSource::Client, Wanted::Rects(vec![rect(0, 0, 10, 10)]))
        );
        assert!(wants(BlurMode::Default, Some(&region), &no_requests).is_none());
        // `blur = true` wins over the client's region and stands without one.
        for client in [None, Some(&region)] {
            let spec = wants(BlurMode::On, client, &on).unwrap();
            assert_eq!((spec.source, spec.wanted), (BlurSource::Rule, Wanted::Whole));
        }
        assert!(wants(BlurMode::On, None, &no_requests).is_some());
        // `"client"` allows a request even where `client_requests` is off, and asks for nothing more.
        assert!(wants(BlurMode::Client, None, &on).is_none());
        assert!(wants(BlurMode::Client, Some(&region), &no_requests).is_some());
        // `blur = false` denies the client.
        assert!(wants(BlurMode::Off, Some(&region), &on).is_none());
        // `[blur] enabled = false` withdraws everything, whatever a rule says.
        for mode in [BlurMode::Default, BlurMode::On, BlurMode::Client, BlurMode::Off] {
            assert!(wants(mode, Some(&region), &disabled).is_none(), "{mode:?}");
        }
        // KDE's request (`null` = the whole surface) follows the same policy.
        let kde = asks(BlurShape::Whole, ClientSource::Kde);
        assert_eq!(wants(BlurMode::Default, Some(&kde), &on).unwrap().wanted, Wanted::Whole);
        assert!(wants(BlurMode::Default, Some(&kde), &no_requests).is_none());
        assert!(client_blur_stands(&resolved(BlurMode::Default), Some(&kde), &on));
        assert!(!client_blur_stands(&resolved(BlurMode::On), Some(&kde), &on));
        assert!(!client_blur_stands(&resolved(BlurMode::Default), None, &on));
    }

    #[test]
    fn parameters_are_the_rules_over_the_global_look() {
        let mut rule = resolved(BlurMode::On);
        rule.look = BlurOverrides {
            size: Some(30.0),
            xray: Some(true),
            radius: Some(8.0),
            ..BlurOverrides::default()
        };
        let spec = blur_spec(&rule, None, &BlurConfig::default()).unwrap();
        assert_eq!(
            (spec.params.size, spec.params.passes, spec.params.xray),
            (30.0, 3, true)
        );
        assert_eq!(spec.params.radius, Some(8.0));
        assert_eq!(spec.params.brightness, BlurConfig::default().brightness);
    }

    #[test]
    fn a_shape_is_the_geometry_cut_by_the_clients_rectangles_and_the_output() {
        let geometry = prect(100, 50, 200, 100);
        let output = prect(0, 0, 1000, 800);
        let scale = Scale::from(1.0);
        // The rule's whole surface.
        assert_eq!(
            shape_of(&Wanted::Whole, (90, 40).into(), geometry, scale, output),
            [geometry]
        );
        // A client rectangle in surface coordinates, clipped to the geometry (it sticks out of the top and the right).
        let wanted = Wanted::Rects(vec![rect(0, 0, 50, 30), rect(150, 20, 100, 200)]);
        let shape = shape_of(&wanted, (90, 40).into(), geometry, scale, output);
        assert_eq!(shape, [prect(100, 50, 40, 20), prect(240, 60, 60, 90)]);
        // The part of a window off the output is cut off; fully off is nothing.
        assert_eq!(
            shape_of(&Wanted::Whole, (0, 0).into(), prect(900, 700, 200, 200), scale, output),
            [prect(900, 700, 100, 100)]
        );
        assert!(shape_of(&Wanted::Whole, (0, 0).into(), prect(2000, 0, 10, 10), scale, output).is_empty());
        // At 1.5 the rectangles share edges with the decoration's rounding.
        let scale = Scale::from(1.5);
        let shape = shape_of(
            &Wanted::Rects(vec![rect(0, 0, 3, 3)]),
            (1, 1).into(),
            prect(0, 0, 100, 100),
            scale,
            output,
        );
        assert_eq!(shape, [physical_rect((1, 1).into(), rect(0, 0, 3, 3), scale)]);
        // More pieces than the limit become their bounding box.
        let many: Vec<_> = (0..20).map(|i| rect(i * 10, 0, 5, 5)).collect();
        let shape = shape_of(
            &Wanted::Rects(many),
            (0, 0).into(),
            prect(0, 0, 400, 100),
            Scale::from(1.0),
            output,
        );
        assert_eq!(shape, [prect(0, 0, 195, 5)]);
    }

    #[test]
    fn a_surface_opaque_over_its_shape_needs_no_backdrop() {
        let shape = [prect(0, 0, 100, 100)];
        assert!(covered(&shape, &[prect(0, 0, 100, 100)]));
        assert!(covered(&shape, &[prect(0, 0, 60, 100), prect(50, 0, 50, 100)]));
        assert!(!covered(&shape, &[prect(0, 0, 100, 99)]));
        assert!(!covered(&shape, &[]));
        // A rounded corner square is not opaque: the backdrop shows there.
        assert!(!covered(&shape, &[prect(4, 0, 96, 100), prect(0, 4, 4, 96)]));
    }
}
