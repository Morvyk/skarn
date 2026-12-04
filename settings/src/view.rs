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
        let identify = app
            .connection
            .as_ref()
            .filter(|c| c.features.iter().any(|f| f == "identify-outputs"))
            .map(|_| Message::Identify);
        let tool = |label: &'static str, message: Option<Message>| {
            button(text(label).size(13))
                .style(button::secondary)
                .padding([4, 10])
                .on_press_maybe(message)
        };
        content = content
            .push(
                container(iced::widget::canvas(Canvas { layout: &app.monitors }).width(Fill).height(260))
                    .style(|theme: &iced::Theme| {
                        container::Style::default()
                            .background(theme.extended_palette().background.weakest.color)
                            .border(iced::Border {
                                color: theme.extended_palette().background.strong.color,
                                width: 1.0,
                                radius: 10.0.into(),
                            })
                    })
                    .padding(8),
            )
            .push(
                row![
                    crate::style::subtle(
                        "Click a monitor to change it; drag it to move it. Arrow keys nudge, scroll zooms."
                    )
                    .width(Fill),
                    tool("Identify", identify),
                    tool("Fix arrangement", Some(Message::Monitor(Edit::Arrange))),
                    tool("Fit", Some(Message::Monitor(Edit::Fit))),
                ]
                .spacing(8)
                .align_y(iced::Alignment::Center),
            );
        if !app.monitors.valid() {
            content = content.push(text(
                "Monitors overlap or do not touch. Fix arrangement places them edge to edge.",
            ));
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
    // A page's own editors: a preview goes above its settings, the rest (rules, searches, tools)
    // below them.
    let extras_first = matches!(app.model.page.as_str(), "Appearance" | "Advanced");
    if app.model.search.is_empty() && extras_first {
        content = content.push(crate::pages::extra(app));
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
        if app.model.search.trim().is_empty() {
            content = content.push(page_fields(app, &app.model.page));
            if !extras_first {
                content = content.push(crate::pages::extra(app));
                if app.model.page == "Effects" {
                    content = content.push(crate::rule_view::view(app));
                }
            }
        } else {
            content = content.push(search_fields(app));
        }
        if !app.model.search.trim().is_empty() {
            for target in crate::pages::workspace_targets(app)
                .into_iter()
                .chain(crate::pages::device_targets(app))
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
    let status = if app.saving {
        "Saving…"
    } else if app.model.dirty() {
        "Unsaved changes"
    } else {
        "No unsaved changes"
    };
    let mut footer = column![row![
        column![
            text(status).size(14),
            crate::style::subtle(app.options.config.display().to_string()).size(11)
        ]
        .spacing(2)
        .width(Fill),
        button("Undo").style(button::text).on_press(Message::Undo),
        button("Redo").style(button::text).on_press(Message::Redo),
        button("Discard changes")
            .style(button::secondary)
            .on_press(Message::Discard),
        apply
    ]
    .spacing(8)
    .align_y(iced::Alignment::Center)]
    .spacing(8)
    .padding([12, 20]);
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
    let mut bottom = column![];
    if !app.report.is_empty() {
        // The validator's report: its first line, the rest on request.
        let open = app.pages.advanced_open.contains("report");
        let first = app.report.lines().next().unwrap_or_default();
        let more = app.report.lines().nth(1).is_some();
        let mut report = row![if open {
            Element::from(scrollable(crate::style::subtle(&app.report).size(12)).width(Fill))
        } else {
            crate::style::subtle(first).size(12).width(Fill).into()
        }]
        .spacing(8)
        .align_y(iced::Alignment::Center);
        if more {
            report = report.push(crate::style::quiet(
                if open { "Less" } else { "Details" },
                Message::PageEdit(crate::pages::Edit::ToggleAdvanced("report".into())),
            ));
        }
        report = report.push(crate::style::quiet(
            "Dismiss",
            Message::PageEdit(crate::pages::Edit::DismissReport),
        ));
        bottom = bottom.push(
            container(report)
                .max_height(120)
                .padding([6, 20])
                .width(Fill)
                .style(bar),
        );
    }
    bottom = bottom.push(container(footer).width(Fill).style(bar));
    // The bar is drawn in a layer of its own, over the page's bottom edge: a pick list's text,
    // which clips to the window rather than to the page, never shows through it. The page ends
    // with room for the bar, so its last setting can always be scrolled into view.
    let room = 90.0
        + if app.report.is_empty() { 0.0 } else { 40.0 }
        + if app.trial.is_some() { 110.0 } else { 0.0 }
        + if app.pages.dialog.is_some() {
            50.0
        } else {
            0.0
        };
    let body = iced::widget::stack![
        scrollable(column![content, iced::widget::space().height(room)]).height(Fill),
        column![iced::widget::space().height(Fill), bottom]
    ];
    row![sidebar, body.width(Fill)].height(Fill).into()
}

/// The bottom bar (the validator's report, the confirmation and the footer): opaque, so the
/// page never shows through it when the window is short.
fn bar(theme: &iced::Theme) -> container::Style {
    container::Style::default().background(theme.palette().background)
}

/// A page's own settings: the everyday ones in their sections, then the "Advanced" disclosure
/// with the rest (the fields marked `advanced` in the inventory).
fn page_fields<'a>(app: &'a App, page: &str) -> Element<'a, Message> {
    let indices: Vec<usize> = schema::fields()
        .iter()
        .enumerate()
        .filter(|(_, field)| !field.dynamic() && field.page == page)
        .map(|(index, _)| index)
        .collect();
    let (advanced, common): (Vec<usize>, Vec<usize>) = indices
        .into_iter()
        .partition(|index| schema::fields()[*index].advanced);
    let mut body = column![].spacing(22);
    for part in sections(app, &common) {
        body = body.push(part);
    }
    if !advanced.is_empty() {
        let open = app.pages.advanced_open.contains(page);
        body = body.push(crate::style::disclosure(
            format!("Advanced settings ({})", advanced.len()),
            open,
            Message::PageEdit(crate::pages::Edit::ToggleAdvanced(page.to_owned())),
        ));
        if open {
            for part in sections(app, &advanced) {
                body = body.push(part);
            }
        }
    }
    body.into()
}

/// The fields `indices` grouped by their section, in the order the sections first appear.
fn sections<'a>(app: &'a App, indices: &[usize]) -> Vec<Element<'a, Message>> {
    let mut order: Vec<Option<&'static str>> = Vec::new();
    for index in indices {
        let section = schema::fields()[*index].section.as_deref();
        if !order.contains(&section) {
            order.push(section);
        }
    }
    order
        .into_iter()
        .filter_map(|section| {
            let rows = indices
                .iter()
                .filter(|index| schema::fields()[**index].section.as_deref() == section)
                .map(|index| crate::controls::view(app, crate::controls::Target::at(*index)))
                .collect();
            crate::style::section(section, rows)
        })
        .collect()
}

/// The settings that match the search, advanced ones included, grouped by page.
fn search_fields(app: &App) -> Element<'_, Message> {
    let mut body = column![].spacing(22);
    for page in schema::PAGES {
        let rows: Vec<_> = schema::fields()
            .iter()
            .enumerate()
            .filter(|(_, field)| {
                !field.dynamic() && field.page == *page && field.matches(&app.model.search)
            })
            .map(|(index, _)| crate::controls::view(app, crate::controls::Target::at(index)))
            .collect();
        if let Some(part) = crate::style::section(Some(page), rows) {
            body = body.push(part);
        }
    }
    body.into()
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
        app.model.search = "screenshot".into();
        let mut ui = Simulator::with_size(iced::Settings::default(), (1100., 900.), view(&app));
        ui.click("Print").unwrap();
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
