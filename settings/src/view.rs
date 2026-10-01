//! The shell and typed schema controls. Dedicated editors use the same field metadata.

use crate::app::{App, Message};
use iced::widget::{
    button, checkbox, column, container, pick_list, row, scrollable, text, text_input, Column,
};
use iced::{Element, Fill};
use skarn_settings::schema::{self, Kind};

pub fn view(app: &App) -> Element<'_, Message> {
    let navigation =
        schema::PAGES
            .iter()
            .enumerate()
            .fold(Column::new().spacing(4), |items, (index, page)| {
                let mut label = row![].spacing(8);
                if let Some(Some(icon)) = app.icons.get(index) {
                    label = label.push(iced::widget::svg(icon.clone()).width(20).height(20));
                }
                label = label.push(text(*page));
                items.push(
                    button(label)
                        .width(Fill)
                        .on_press(Message::Page((*page).into())),
                )
            });
    let sidebar = container(
        column![
            text("Skarn").size(26),
            text_input("Search settings…", &app.model.search)
                .on_input(Message::Search)
                .id("search"),
            scrollable(navigation)
        ]
        .spacing(16),
    )
    .padding(16)
    .width(230);
    let mut content = column![text(app.model.page.clone()).size(28)]
        .spacing(18)
        .padding(20);
    if app.model.page == "Monitors" && app.model.search.is_empty() {
        use crate::monitor_canvas::{Canvas, Edit};
        content = content.push(iced::widget::canvas(Canvas { layout: &app.monitors }).width(Fill).height(330))
            .push(row![button("Fit displays").on_press(Message::Monitor(Edit::Fit)), button("Identify displays").on_press_maybe(app.connection.as_ref().filter(|c| c.features.iter().any(|f| f == "identify-outputs")).map(|_| Message::Identify)), button("Arrange displays").on_press(Message::Monitor(Edit::Arrange))].spacing(8))
            .push(text("Drag displays to connect their edges. Arrows move by 1 pixel; Shift moves by 10. Scroll to zoom, middle-drag to pan.").size(13));
        if !app.monitors.valid() {
            content = content.push(text("The current layout has overlaps or disconnected groups. Arrange displays to preview a connected layout."));
        }
        if let Some(monitor) = app.monitors.selected() {
            content = content.push(
                text(format!(
                    "Selected: {}{}",
                    monitor.name,
                    if monitor.connected {
                        ""
                    } else {
                        " (disconnected)"
                    }
                ))
                .size(18),
            );
        }
    }
    if app.model.page == "Monitors" && app.model.search.is_empty() {
        content = content.push(crate::monitor_options::view(app));
    }
    if app.model.page == "Hotkeys" {
        content = content.push(crate::hotkey_view::view(app));
    }
    if app.model.page == "Advanced" {
        content = content.push(
            text(
                app.invalid_source
                    .clone()
                    .unwrap_or_else(|| app.model.document.text()),
            )
            .font(iced::Font::MONOSPACE),
        );
    } else {
        for (index, field) in schema::fields().iter().enumerate().filter(|(_, field)| {
            !field.dynamic()
                && if app.model.search.trim().is_empty() {
                    field.page == app.model.page
                } else {
                    field.matches(&app.model.search)
                }
        }) {
            let value = app.model.field_text(field);
            let control: Element<'_, Message> = match field.kind {
                Kind::Bool => checkbox(value == "true")
                    .label("Enabled")
                    .on_toggle(move |on| Message::Edit(index, on.to_string()))
                    .into(),
                Kind::Enum if !field.choices.is_empty() => {
                    pick_list(field.choices.clone(), Some(value), move |value| {
                        Message::Edit(index, value)
                    })
                    .into()
                }
                _ => text_input("Automatic / inherited", &value)
                    .on_input(move |value| Message::Edit(index, value))
                    .id(format!("field-{}", field.id()))
                    .width(Fill)
                    .into(),
            };
            let help = if app.expanded_help.contains(&index) {
                field.help.clone()
            } else {
                field.help.chars().take(160).collect()
            };
            let mut field_row = column![
                row![
                    text(field.label.clone()).width(Fill),
                    button("Reset").on_press(Message::Reset(index))
                ]
                .spacing(8),
                control,
                text(help).size(13),
                text(field.id()).size(11),
            ]
            .spacing(6);
            if field.help.chars().count() > 160 {
                field_row = field_row.push(
                    button(if app.expanded_help.contains(&index) {
                        "Less help"
                    } else {
                        "More help"
                    })
                    .on_press(Message::Help(index)),
                );
            }
            if app.model.conflicts.contains(&field.id()) {
                field_row = field_row.push(
                    row![
                        text("Changed outside Settings"),
                        button("Keep my value").on_press(Message::Resolve(index, true)),
                        button("Use file value").on_press(Message::Resolve(index, false))
                    ]
                    .spacing(8),
                );
            }
            content = content.push(field_row);
        }
    }
    let mut apply = button(if app.saving { "Saving…" } else { "Apply" });
    if !app.saving
        && app.model.dirty()
        && app.invalid_source.is_none()
        && app.model.conflicts.is_empty()
    {
        apply = apply.on_press(Message::Apply);
    }
    let mut footer = column![
        text(app.options.config.display().to_string()).size(12),
        row![
            button("Undo").on_press(Message::Undo),
            button("Redo").on_press(Message::Redo),
            button("Discard changes").on_press(Message::Discard),
            apply
        ]
        .spacing(8),
    ]
    .spacing(8)
    .padding(12);
    if let Some(trial) = &app.trial {
        let seconds = trial
            .deadline
            .saturating_duration_since(std::time::Instant::now())
            .as_secs()
            + 1;
        let mut keep = button("Keep these settings");
        let mut revert = button("Revert");
        if !trial.persisting {
            keep = keep.on_press(Message::KeepPreview);
            revert = revert.on_press(Message::RevertPreview);
        }
        footer = column![
            text(if trial.persisting {
                "Saving confirmed settings…".into()
            } else {
                format!("Keep these settings? Reverting in {seconds} seconds")
            })
            .size(18),
            row![revert, keep].spacing(12),
            footer
        ]
        .spacing(10)
        .padding(12);
    }
    let mut body = column![scrollable(content).height(Fill)];
    if !app.report.is_empty() {
        body = body.push(container(scrollable(text(&app.report).size(13)).height(100)).padding(12));
    }
    body = body.push(footer);
    row![sidebar, body.width(Fill)].height(Fill).into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Options;
    use iced_test::simulator::Simulator;

    fn app(dir: &std::path::Path) -> App {
        App::open(Options {
            config: dir.join("config.toml"),
            socket: None,
            offline: true,
            validator: "never-run-by-view-tests".into(),
        })
        .unwrap()
    }

    #[test]
    fn every_page_can_be_selected_without_a_display() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app(dir.path());
        for page in schema::PAGES {
            let messages: Vec<_> = {
                let mut ui =
                    Simulator::with_size(iced::Settings::default(), (1100., 900.), view(&app));
                ui.click(*page).unwrap();
                ui.into_messages().collect()
            };
            for message in messages {
                let _ = app.update(message);
            }
            assert_eq!(&app.model.page, page);
        }
    }

    #[test]
    fn a_real_text_widget_edits_the_model_and_preserves_toml_comments() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            "# keep this\n[general]\ncursor_theme = \"\"\n",
        )
        .unwrap();
        let mut app = app(dir.path());
        let messages: Vec<_> = {
            let mut ui = Simulator::with_size(iced::Settings::default(), (1100., 900.), view(&app));
            ui.click(iced::widget::Id::from("field-general.cursor_theme"))
                .unwrap();
            ui.typewrite("Adwaita");
            ui.into_messages().collect()
        };
        for message in messages {
            let _ = app.update(message);
        }
        let field = schema::fields()
            .iter()
            .find(|f| f.id() == "general.cursor_theme")
            .unwrap();
        app.model.commit_field(field, false).unwrap();
        assert!(app
            .model
            .document
            .text()
            .contains("cursor_theme = \"Adwaita\""));
        assert!(app.model.document.text().starts_with("# keep this\n"));
    }
}
