//! The shell and typed schema controls. Dedicated editors use the same field metadata.

use crate::app::{App, Message};
use iced::widget::{button, column, container, row, scrollable, text, text_input, Column};
use iced::{Element, Fill};
use skarn_settings::schema;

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
                label = label.push(text(*page).font(app.pages.font));
                items.push(
                    button(label)
                        .style(if app.model.page == *page {
                            button::primary
                        } else {
                            button::text
                        })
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
    let mut content = column![text(if app.model.search.trim().is_empty() {
        &app.model.page
    } else {
        "Search results"
    })
    .size(28)
    .font(app.pages.font)]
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
    if app.model.page == "Hotkeys"
        || (!app.model.search.trim().is_empty()
            && crate::hotkeys::rows(
                &app.model.document,
                app.live.as_ref().map(|s| s.binds.as_slice()).unwrap_or(&[]),
            )
            .iter()
            .any(|row| row.matches(&app.model.search)))
    {
        content = content.push(crate::hotkey_view::view(app));
    }
    if app.model.search.is_empty() {
        content = content.push(crate::pages::extra(app));
        if app.model.page == "Effects" {
            content = content.push(crate::rule_view::view(app));
        }
    }
    if app.model.page == "Advanced" && app.model.search.trim().is_empty() {
        content = content.push(
            text(
                app.invalid_source
                    .clone()
                    .unwrap_or_else(|| app.model.document.text()),
            )
            .font(iced::Font::MONOSPACE),
        );
    } else {
        for (index, _) in schema::fields().iter().enumerate().filter(|(_, field)| {
            !field.dynamic()
                && if app.model.search.trim().is_empty() {
                    field.page == app.model.page
                } else {
                    field.matches(&app.model.search)
                }
        }) {
            content = content.push(crate::controls::view(
                app,
                crate::controls::Target::at(index),
            ));
        }
        if !app.model.search.trim().is_empty() {
            for target in crate::pages::workspace_targets(app)
                .into_iter()
                .filter(|target| target.field().matches(&app.model.search))
            {
                content = content.push(crate::controls::view(app, target));
            }
            for target in crate::rule_view::all_targets(app)
                .into_iter()
                .filter(|target| target.field().matches(&app.model.search))
            {
                content = content.push(crate::controls::view(app, target));
            }
            for field in schema::fields()
                .iter()
                .filter(|field| field.dynamic() && field.matches(&app.model.search))
            {
                content = content.push(
                    button(text(format!("{} — {}", field.label, field.id()))).on_press(
                        Message::PageEdit(crate::pages::Edit::SearchPage(field.page.clone())),
                    ),
                );
            }
        }
    }

    let mut apply = button(if app.saving { "Saving…" } else { "Apply" });
    if !app.saving
        && !app.pages.validating
        && !app.pages.io_busy
        && app.pages.dialog.is_none()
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
    if app.pages.dialog.is_some() {
        footer = footer.push(
            row![
                text("File chooser is open"),
                button("Cancel file selection")
                    .on_press(Message::PageEdit(crate::pages::Edit::CancelDialog))
            ]
            .spacing(8),
        );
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
    fn global_search_reaches_fields_from_advanced_and_shortcuts_from_general() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app(dir.path());
        app.model.page = "Advanced".into();
        app.model.search = "input.accel_speed".into();
        let mut ui = Simulator::with_size(iced::Settings::default(), (1100., 900.), view(&app));
        ui.click(iced::widget::Id::from("field-input.accel_speed"))
            .unwrap();
        drop(ui);
        app.model.page = "General".into();
        app.model.search = "close-window".into();
        let mut ui = Simulator::with_size(iced::Settings::default(), (1100., 900.), view(&app));
        ui.click("Alt+F4").unwrap();
        assert!(ui.into_messages().any(|message| matches!(
            message,
            Message::Hotkey(crate::hotkey_view::Edit::Open(Some(_)))
        )));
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
