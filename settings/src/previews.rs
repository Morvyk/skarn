//! Small local previews use the draft values, without applying a compositor change. The frame
//! follows decoration geometry; the blur sample approximates the compositor's downsampled blur.
use crate::{
    app::{App, Message},
    pages,
};
use iced::{
    mouse,
    widget::{
        canvas::{self, Frame, Geometry, Path, Stroke},
        column, image,
    },
    Color, Element, Fill, Point, Rectangle, Renderer, Size, Theme,
};
fn number(app: &App, name: &str) -> f32 {
    app.model
        .field_text(pages::field(name))
        .parse()
        .unwrap_or(0.0)
}
fn color(app: &App, name: &str) -> Color {
    crate::theme::rgba(&app.model.field_text(pages::field(name))).unwrap_or(Color::BLACK)
}
struct FramePreview<'a>(&'a App);
impl canvas::Program<Message> for FramePreview<'_> {
    type State = ();
    fn draw(
        &self,
        _: &(),
        renderer: &Renderer,
        _: &Theme,
        bounds: Rectangle,
        _: mouse::Cursor,
    ) -> Vec<Geometry> {
        let app = self.0;
        let mut frame = Frame::new(renderer, bounds.size());
        let width = (bounds.width - 28.).max(50.);
        let height = 175.;
        let border = number(app, "decorations.border_width").clamp(0., 25.);
        let title = number(app, "decorations.titlebar_height").clamp(0., 100.);
        let radius = number(app, "decorations.corner_radius").clamp(0., 50.);
        let outer = Path::rounded_rectangle(
            Point::new(14., 14.),
            Size::new(width, height),
            radius.into(),
        );
        frame.fill(&outer, color(app, "decorations.active_background"));
        if border > 0. {
            frame.stroke(
                &outer,
                Stroke::default()
                    .with_width(border)
                    .with_color(color(app, "decorations.active_border")),
            );
        }
        frame.fill_rectangle(
            Point::new(14. + border, 14. + title + border),
            Size::new(
                (width - 2. * border).max(1.),
                (height - title - 2. * border).max(1.),
            ),
            color(app, "decorations.inactive_background"),
        );
        frame.fill_text(canvas::Text {
            content: "Window title".into(),
            position: Point::new(28., 14. + title / 2.),
            color: color(app, "decorations.active_text"),
            font: app.pages.font,
            size: number(app, "decorations.font_size").clamp(6., 60.).into(),
            align_y: iced::alignment::Vertical::Center,
            ..Default::default()
        });
        for (i, label) in ["−", "□", "×"].iter().enumerate() {
            frame.fill_text(canvas::Text {
                content: label.to_string(),
                position: Point::new(width - 70. + i as f32 * 28., 14. + title / 2.),
                color: if i == 2 {
                    color(app, "decorations.close_hover")
                } else {
                    color(app, "decorations.active_text")
                },
                size: 17.into(),
                align_y: iced::alignment::Vertical::Center,
                ..Default::default()
            });
        }
        frame.fill_text(canvas::Text {
            content: "Fonts, colours and frame geometry update as you edit.".into(),
            position: Point::new(30., 70. + title / 2.),
            color: color(app, "decorations.inactive_text"),
            font: app.pages.font,
            size: 13.into(),
            ..Default::default()
        });
        vec![frame.into_geometry()]
    }
}
pub fn decorations(app: &App) -> Element<'_, Message> {
    iced::widget::canvas(FramePreview(app))
        .width(Fill)
        .height(205)
        .into()
}

pub fn blur(app: &App) -> Element<'_, Message> {
    let fields = [
        "blur.size",
        "blur.passes",
        "blur.noise",
        "blur.brightness",
        "blur.contrast",
        "blur.vibrancy",
        "blur.vibrancy_darkness",
    ];
    let parameters: Vec<f32> = fields.iter().map(|name| number(app, name)).collect();
    let enabled = app.model.field_text(pages::field("blur.enabled")) == "true";
    let mut key: Vec<u32> = parameters.iter().map(|n| n.to_bits()).collect();
    key.push(u32::from(enabled));
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::BTreeMap<Vec<u32>, iced::widget::image::Handle>>,
    > = std::sync::OnceLock::new();
    let mut cache = CACHE.get_or_init(Default::default).lock().unwrap();
    let handle = if let Some(handle) = cache.get(&key) {
        handle.clone()
    } else {
        let handle = iced::widget::image::Handle::from_rgba(240, 96, sample(&parameters, enabled));
        if cache.len() >= 32 {
            cache.clear();
        }
        cache.insert(key, handle.clone());
        handle
    };
    column![
        crate::style::heading("Blur preview (approximation)"),
        image(handle)
            .width(Fill)
            .height(160)
            .content_fit(iced::ContentFit::Fill)
    ]
    .spacing(8)
    .into()
}
fn sample(p: &[f32], enabled: bool) -> Vec<u8> {
    let (width, height) = (240, 96);
    let mut pixels: Vec<[f32; 3]> = (0..width * height)
        .map(|i| {
            let x = (i % width) as f32 / width as f32;
            let y = (i / width) as f32 / height as f32;
            let tile = ((i % width / 24 + i / width / 24) % 2) as f32;
            [0.1 + 0.7 * x, 0.15 + 0.5 * y, 0.2 + 0.6 * tile]
        })
        .collect();
    if enabled {
        let radius = (p[0] / 4.).round().clamp(1., 32.) as usize;
        for _ in 0..(p[1] as usize).clamp(1, 6) {
            for horizontal in [true, false] {
                let previous = pixels.clone();
                for y in 0..height {
                    for x in 0..width {
                        let mut sum = [0.; 3];
                        let mut count = 0.;
                        for delta in -(radius as isize)..=radius as isize {
                            let (sx, sy) = if horizontal {
                                (
                                    (x as isize + delta).clamp(0, width as isize - 1) as usize,
                                    y,
                                )
                            } else {
                                (
                                    x,
                                    (y as isize + delta).clamp(0, height as isize - 1) as usize,
                                )
                            };
                            for (sum, value) in sum.iter_mut().zip(previous[sy * width + sx]) {
                                *sum += value;
                            }
                            count += 1.;
                        }
                        pixels[y * width + x] = sum.map(|n| n / count);
                    }
                }
            }
        }
    }
    pixels
        .into_iter()
        .enumerate()
        .flat_map(|(i, mut rgb)| {
            if enabled {
                let grey = rgb[0] * 0.2126 + rgb[1] * 0.7152 + rgb[2] * 0.0722;
                for value in &mut rgb {
                    *value = ((*value - grey) * (1. + p[5] * (1. - p[6] * grey)) + grey - 0.5)
                        * p[4]
                        + 0.5;
                    *value *= p[3];
                    *value += (((i * 1664525 + 1013904223) % 256) as f32 / 255. - 0.5) * p[2];
                }
            }
            [
                (rgb[0].clamp(0., 1.) * 255.) as u8,
                (rgb[1].clamp(0., 1.) * 255.) as u8,
                (rgb[2].clamp(0., 1.) * 255.) as u8,
                255,
            ]
        })
        .collect()
}
