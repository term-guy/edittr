//! The formatting toolbar above Markdown files, and the Markdown formatting commands
//! (Ctrl/Cmd+B, Ctrl/Cmd+I, ...), applied by `md_format`.

use super::*;
use crate::md_format::{Action, JIRA_COLORS, JIRA_EMOTICONS};

/// What a toolbar button asks for; the app runs it after drawing.
pub(super) enum ToolbarAction {
    Run(Command),
}

/// Columns and rows of the next table from the toolbar.
pub(super) struct TableSize {
    columns: u8,
    rows: u8,
}

impl Default for TableSize {
    fn default() -> Self {
        Self { columns: 3, rows: 2 }
    }
}

fn hint(text: &str, command: Command, ctx: &egui::Context) -> String {
    let shortcut = commands::COMMANDS
        .iter()
        .find(|entry| entry.id == command)
        .map(|entry| entry.shortcut_text(ctx))
        .unwrap_or_default();
    if shortcut.is_empty() {
        text.to_owned()
    } else {
        format!("{text} ({shortcut})")
    }
}

fn button(ui: &mut egui::Ui, label: impl Into<egui::WidgetText>, tip: &str, action: Action, out: &mut Option<ToolbarAction>) {
    let command = Command::Markdown(action);
    if ui
        .add(egui::Button::new(label).frame(false).min_size(egui::vec2(24.0, 22.0)))
        .on_hover_text(hint(tip, command, ui.ctx()))
        .clicked()
    {
        *out = Some(ToolbarAction::Run(command));
    }
}

fn menu_item(ui: &mut egui::Ui, label: impl Into<egui::WidgetText>, action: Action, out: &mut Option<ToolbarAction>) {
    if ui.button(label).clicked() {
        *out = Some(ToolbarAction::Run(Command::Markdown(action)));
        ui.close();
    }
}

/// The toolbar row; returns the chosen action.
/// `preview_open`: the preview (with its own Copy for Jira) is showing.
pub(super) fn toolbar(ui: &mut egui::Ui, table: &mut TableSize, preview_open: bool) -> Option<ToolbarAction> {
    let mut out = None;
    // Wraps onto more rows when the editor is narrow (e.g. next to the preview).
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 2.0;
        ui.menu_button(format!("Heading {}", ic::CARET_DOWN), |ui| {
            menu_item(ui, "Normal text", Action::Heading(0), &mut out);
            for (level, size) in [(1u8, 20.0), (2, 18.0), (3, 16.0), (4, 15.0), (5, 14.0), (6, 13.0)] {
                menu_item(
                    ui,
                    RichText::new(format!("Heading {level}")).size(size).strong(),
                    Action::Heading(level),
                    &mut out,
                );
            }
        })
        .response
        .on_hover_text("Heading level of the current lines");
        ui.separator();
        button(ui, RichText::new("B").strong(), "Bold", Action::Bold, &mut out);
        button(ui, RichText::new("I").italics(), "Italic", Action::Italic, &mut out);
        button(
            ui,
            RichText::new("S").strikethrough(),
            "Strikethrough",
            Action::Strikethrough,
            &mut out,
        );
        button(ui, RichText::new("</>").monospace(), "Inline code", Action::InlineCode, &mut out);
        button(ui, "Link", "Link", Action::Link, &mut out);
        if ui
            .add(egui::Button::new("Image").frame(false).min_size(egui::vec2(24.0, 22.0)))
            .on_hover_text("Insert image files (copied to the images folder next to this file). Pasting images also works.")
            .clicked()
        {
            out = Some(ToolbarAction::Run(Command::InsertImage));
        }
        ui.separator();
        button(ui, "•", "Bulleted list", Action::BulletList, &mut out);
        button(ui, "1.", "Numbered list", Action::NumberedList, &mut out);
        button(ui, ic::CHECK_SQUARE, "Task list (checkboxes)", Action::TaskList, &mut out);
        button(ui, "“", "Quote", Action::Quote, &mut out);
        button(ui, RichText::new("{ }").monospace(), "Code block", Action::CodeBlock, &mut out);
        button(ui, "—", "Horizontal line", Action::Rule, &mut out);
        ui.menu_button(format!("{} Table {}", ic::ROWS, ic::CARET_DOWN), |ui| {
            ui.horizontal(|ui| {
                ui.label("Columns");
                ui.add(egui::DragValue::new(&mut table.columns).range(1..=12));
                ui.label("Rows");
                ui.add(egui::DragValue::new(&mut table.rows).range(1..=50));
            });
            let action = Action::Table {
                columns: table.columns,
                rows: table.rows,
            };
            menu_item(ui, "Insert table", action, &mut out);
            ui.weak("With lines selected (tab or comma separated, e.g. from a spreadsheet), they become the table.");
        })
        .response
        .on_hover_text("Insert a table, or turn the selected lines into one");
        ui.separator();
        ui.menu_button(format!("Jira {}", ic::CARET_DOWN), |ui| {
            ui.weak("Kept as is by Copy for Jira");
            menu_item(ui, "Mention  [~user]", Action::JiraMention, &mut out);
            ui.menu_button("Colored text  {color}", |ui| {
                for (i, color) in JIRA_COLORS.iter().enumerate() {
                    menu_item(ui, *color, Action::JiraColor(i as u8), &mut out);
                }
            });
            menu_item(ui, "Panel  {panel}", Action::JiraPanel, &mut out);
            menu_item(ui, "No format block  {noformat}", Action::JiraNoformat, &mut out);
            ui.menu_button("Emoticon", |ui| {
                for (i, (markup, name)) in JIRA_EMOTICONS.iter().enumerate() {
                    menu_item(ui, format!("{markup}  {name}"), Action::JiraEmoticon(i as u8), &mut out);
                }
            });
        })
        .response
        .on_hover_text("Jira wiki markup that passes through Copy for Jira unchanged");
        if !preview_open {
            ui.separator();
            if ui
                .add(egui::Button::new(format!("{} Copy for Jira", ic::FILES)).frame(false))
                .on_hover_text("Copy as rich text with images, with Jira wiki markup as plain text")
                .clicked()
            {
                out = Some(ToolbarAction::Run(Command::CopyForJira));
            }
            if ui
                .add(egui::Button::new(format!("{} Preview", ic::EYE)).frame(false))
                .on_hover_text("Open the preview to the side")
                .clicked()
            {
                out = Some(ToolbarAction::Run(Command::MarkdownPreview));
            }
        }
    });
    out
}

impl App {
    /// The active tab is an editable Markdown file.
    pub(super) fn markdown_active(&self) -> bool {
        matches!(self.tabs.get(self.active), Some(Tab::File(doc)) if notes::is_markdown(doc) && !doc.read_only)
    }

    /// Apply a formatting action to the active Markdown file's selection (one undoable edit).
    pub(super) fn markdown_format(&mut self, action: Action) {
        if !self.markdown_active() {
            self.message = "Formatting works in Markdown files".into();
            return;
        }
        let Some(Tab::File(doc)) = self.tabs.get_mut(self.active) else {
            return;
        };
        let edit = crate::md_format::apply(&doc.text, doc.ed.primary().range(), action);
        doc.ed.replace(&mut doc.text, edit.range, &edit.insert);
        doc.version += 1;
        doc.edited_at = Some(std::time::Instant::now());
        let chars = |byte: usize| doc.text[..byte.min(doc.text.len())].chars().count();
        // Selects the result and gives the editor the focus back (from a toolbar button).
        doc.goto = Some((chars(edit.select.start), chars(edit.select.end)));
    }

    pub(super) fn request_insert_image(&mut self) {
        match self.tabs.get(self.active) {
            Some(Tab::File(doc)) if self.markdown_active() => self.insert_image_request = Some(doc.id),
            _ => self.message = "Images can be inserted in Markdown files".into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_app(ctx: &egui::Context) -> (App, std::thread::JoinHandle<()>) {
        let cc = eframe::CreationContext::_new_kittest(ctx.clone());
        let (writer, worker) = SettingsWriter::start();
        let startup = Startup {
            root: None,
            file: None,
            restore: false,
            window: Default::default(),
        };
        (App::new(&cc, startup, Default::default(), writer, None), worker)
    }

    /// Press Ctrl/Cmd+B in a frame; returns whether the key was left for others.
    fn press_bold(app: &mut App, ctx: &egui::Context) -> bool {
        let mut left = false;
        let mut frame = ctx.run_ui(
            egui::RawInput {
                events: vec![egui::Event::Key {
                    key: Key::B,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::COMMAND,
                }],
                ..Default::default()
            },
            |ui| {
                app.shortcuts(ui.ctx());
                left = ui.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Key { key: Key::B, .. })));
            },
        );
        frame.textures_delta.clear();
        left
    }

    #[test]
    fn bold_shortcut_formats_markdown_only() {
        let ctx = egui::Context::default();
        let (mut app, worker) = test_app(&ctx);
        let dir = std::env::temp_dir();
        app.add_file_tab(&dir.join("note.md"), "a word".into(), false, Encoding::default());
        app.add_file_tab(&dir.join("main.rs"), "a word".into(), false, Encoding::default());
        for i in 0..2 {
            if let Tab::File(doc) = &mut app.tabs[i] {
                doc.ed.select(2..6);
            }
        }
        app.active = 0;
        assert!(!press_bold(&mut app, &ctx));
        let Tab::File(doc) = &app.tabs[0] else { unreachable!() };
        assert_eq!(doc.text, "a **word**");
        assert_eq!(doc.goto, Some((4, 8)), "the word stays selected");

        app.active = 1;
        assert!(press_bold(&mut app, &ctx), "Ctrl+B is left alone outside Markdown");
        let Tab::File(doc) = &app.tabs[1] else { unreachable!() };
        assert_eq!(doc.text, "a word");
        drop(app);
        worker.join().unwrap();
    }
}
