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
        .add(egui::Button::new(label).min_size(egui::vec2(26.0, 22.0)))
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
/// `jira_label`: the Copy for Jira button's text (it says which image comes next).
pub(super) fn toolbar(
    ui: &mut egui::Ui,
    table: &mut TableSize,
    preview_open: bool,
    jira_label: &str,
    jira_pending: bool,
) -> Option<ToolbarAction> {
    let mut out = None;
    // Wraps onto more rows when the editor is narrow (e.g. next to the preview).
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 3.0;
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
            .add(egui::Button::new("Image").min_size(egui::vec2(26.0, 22.0)))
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
                .add(egui::Button::new(format!("{} {jira_label}", ic::FILES)))
                .on_hover_text(
                    "Copies the note as rich text with its first image (Jira keeps one pasted image) and placeholders \
                 for the others; press again to copy each next image and paste it over its placeholder. \
                 The plain-text version is Jira wiki markup.",
                )
                .clicked()
            {
                out = Some(ToolbarAction::Run(Command::CopyForJira));
            }
            if jira_pending
                && ui
                    .add(egui::Button::new(ic::ARROW_U_UP_LEFT))
                    .on_hover_text("Start over: the next Copy for Jira copies the text and the first image again")
                    .clicked()
            {
                out = Some(ToolbarAction::Run(Command::CopyForJiraReset));
            }
            if ui
                .add(egui::Button::new(format!("{} Preview", ic::EYE)))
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
    fn copy_for_jira_steps_through_the_images() {
        let ctx = egui::Context::default();
        let (mut app, worker) = test_app(&ctx);
        let dir = std::env::temp_dir();
        app.add_file_tab(&dir.join("steps.md"), "text".into(), false, Encoding::default());
        let Tab::File(doc) = &app.tabs[0] else { unreachable!() };
        let (id, version) = (doc.id, doc.version);
        assert_eq!(app.jira_label(id), "Copy for Jira");
        // As left by copying the text with image 1 of 3 (that step uses the real clipboard).
        app.jira_steps = Some(notes::JiraSteps::new(
            id,
            version,
            vec![dir.join("a.png"), dir.join("b.png"), dir.join("c.png")],
        ));
        assert_eq!(app.jira_label(id), "Copy image 2/3 for Jira");
        app.copy_for_jira(false);
        assert!(app.jira_image.is_some(), "copies image 2");
        assert_eq!(app.jira_label(id), "Copy image 3/3 for Jira");
        assert!(app.jira_pending(id));
        app.run_command(Command::CopyForJiraReset);
        assert!(!app.jira_pending(id), "reset starts over");
        app.jira_steps = Some(notes::JiraSteps::new(
            id,
            version,
            vec![dir.join("a.png"), dir.join("b.png"), dir.join("c.png")],
        ));
        app.copy_for_jira(false);
        app.copy_for_jira(false);
        assert_eq!(app.jira_label(id), "Copy for Jira", "all images copied");
        assert!(app.jira_steps.is_none());
        // Editing the note starts over.
        app.jira_steps = Some(notes::JiraSteps::new(id, version, vec![dir.join("a.png"), dir.join("b.png")]));
        if let Tab::File(doc) = &mut app.tabs[0] {
            doc.version += 1;
        }
        assert_eq!(app.jira_label(id), "Copy for Jira");
        app.jira_image = None;
        drop(app);
        worker.join().unwrap();
    }

    #[test]
    fn open_folder_asks_this_window_or_a_new_one() {
        let ctx = egui::Context::default();
        let (mut app, worker) = test_app(&ctx);
        let base = std::env::temp_dir().join(format!("edittr-open-choice-{}", std::process::id()));
        let (one, two) = (base.join("one"), base.join("two"));
        std::fs::create_dir_all(&one).unwrap();
        std::fs::create_dir_all(&two).unwrap();
        let (one, two) = (workspace::canonical(&one).unwrap(), workspace::canonical(&two).unwrap());
        let key = |key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Default::default(),
        };
        let frame = |app: &mut App, events: Vec<egui::Event>| {
            let mut chosen = None;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| chosen = app.open_folder_choice_ui(ui.ctx()),
            );
            output.textures_delta.clear();
            chosen
        };
        // An empty window just opens it (the root is set by hand below: opening a workspace
        // for real would write the session and recent folders).
        assert_eq!(app.folder_target(&one), FolderTarget::Here);
        app.root = Some(one.clone());
        assert_eq!(app.folder_target(&one), FolderTarget::Here, "the open folder: nothing to ask");
        assert_eq!(app.folder_target(&two), FolderTarget::Ask);
        app.open_folder_in_new_window = true;
        assert_eq!(
            app.folder_target(&two),
            FolderTarget::NewWindow,
            "Open Folder in New Window doesn't ask"
        );
        app.open_folder_in_new_window = false;
        // Esc cancels, Enter opens it in this window.
        app.open_folder_choice = Some(two.clone());
        assert_eq!(frame(&mut app, vec![]), None);
        assert_eq!(frame(&mut app, vec![key(Key::Escape)]), None);
        assert!(app.open_folder_choice.is_none());
        app.open_folder_choice = Some(two.clone());
        frame(&mut app, vec![]);
        assert_eq!(frame(&mut app, vec![key(Key::Enter)]), Some((two.clone(), false)));
        assert!(app.open_folder_choice.is_none());
        drop(app);
        worker.join().unwrap();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn new_note_asks_for_a_title() {
        let ctx = egui::Context::default();
        let (mut app, worker) = test_app(&ctx);
        let dir = std::env::temp_dir().join(format!("edittr-note-title-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let frame = |app: &mut App, events: Vec<egui::Event>| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| app.note_title_dialog(ui.ctx()),
            );
            output.textures_delta.clear();
        };
        let enter = egui::Event::Key {
            key: Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Default::default(),
        };
        // A typed title replaces the selected default: the file and heading use it.
        app.new_note_in(dir.clone());
        frame(&mut app, vec![]);
        frame(&mut app, vec![egui::Event::Text("Sprint: plan?".into())]);
        frame(&mut app, vec![enter.clone()]);
        assert!(app.note_title.is_none(), "Enter creates the note");
        assert_eq!(
            std::fs::read_to_string(dir.join("Sprint- plan-.md")).unwrap(),
            "# Sprint: plan?\n\n"
        );
        let Some(Tab::File(doc)) = app.tabs.get(app.active) else {
            panic!("the note is open")
        };
        assert_eq!(doc.goto, Some((17, 17)), "the caret below the heading");
        // Keeping the dated default: named by date, with an empty heading to fill in.
        app.new_note_in(dir.clone());
        frame(&mut app, vec![]);
        frame(&mut app, vec![enter]);
        let dated: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("20"))
            .collect();
        assert_eq!(dated.len(), 1, "{dated:?}");
        assert_eq!(std::fs::read_to_string(dir.join(&dated[0])).unwrap(), "# \n");
        drop(app);
        worker.join().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn preview_follows_the_active_markdown_tab() {
        let ctx = egui::Context::default();
        let (mut app, worker) = test_app(&ctx);
        let dir = std::env::temp_dir();
        for name in ["a.md", "main.rs", "b.md"] {
            app.add_file_tab(&dir.join(name), "text".into(), false, Encoding::default());
        }
        let id = |app: &App, i: usize| match &app.tabs[i] {
            Tab::File(doc) => doc.id,
            _ => unreachable!(),
        };
        app.open_markdown_preview(0);
        assert_eq!(app.preview_doc(), Some(id(&app, 0)));
        app.activate_tab(2);
        app.follow_markdown_tab();
        assert_eq!(app.preview_doc(), Some(id(&app, 2)), "another Markdown file: the preview shows it");
        app.activate_tab(1);
        app.follow_markdown_tab();
        assert_eq!(app.preview_doc(), None, "hidden for a non-Markdown file");
        app.activate_tab(0);
        app.follow_markdown_tab();
        assert_eq!(app.preview_doc(), Some(id(&app, 0)), "back for a Markdown file");
        // Closed by the user (or replaced by the split): it stays closed.
        app.show_in_split(1);
        app.activate_tab(2);
        app.follow_markdown_tab();
        assert_eq!(app.preview_doc(), None);
        drop(app);
        worker.join().unwrap();
    }

    #[test]
    fn bold_shortcut_formats_markdown_only() {
        let ctx = egui::Context::default();
        let (mut app, worker) = test_app(&ctx);
        let dir = std::env::temp_dir();
        app.add_file_tab(&dir.join("note.md"), "a word".into(), false, Encoding::default());
        app.add_file_tab(&dir.join("main.rs"), "a word".into(), false, Encoding::default());
        for tab in app.tabs.iter_mut().take(2) {
            if let Tab::File(doc) = tab {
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
