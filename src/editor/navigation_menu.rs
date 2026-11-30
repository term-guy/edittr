use super::{Layout, Lines, State, buffer::Sel, highlights};
use crate::commands::{self, Command};
use eframe::egui::{self, Response};

pub(super) fn show(
    resp: &Response,
    st: &mut State,
    lines: &Lines<'_>,
    lay: &Layout<'_>,
    version: u64,
    highlighted: &[highlights::Highlight],
    gutter_right: f32,
) -> Option<Command> {
    let key = resp.id.with("navigation_menu_position");
    if resp.secondary_clicked()
        && let Some(pos) = resp.interact_pointer_pos()
    {
        // Over the line numbers: the start of that line, and the line's own menu.
        let in_gutter = pos.x < gutter_right;
        let byte = if in_gutter {
            lines.ix.line_start(lay.line_at(pos).min(lines.ix.lines() - 1))
        } else {
            lay.byte_at(lines, pos)
        };
        resp.ctx.data_mut(|data| data.insert_temp(key, (version, byte, in_gutter)));
    }
    let target = resp
        .ctx
        .data(|data| data.get_temp::<(u64, usize, bool)>(key))
        .filter(|&(v, ..)| v == version);
    let in_gutter = target.is_some_and(|(.., g)| g);
    let target = target.map(|(v, byte, _)| (v, byte));
    let mut command = None;
    resp.context_menu(|ui| {
        if in_gutter {
            let entry = commands::entry(Command::CopyLineReference);
            let button = egui::Button::new("Copy line reference").shortcut_text(entry.shortcut_text(ui.ctx()));
            if ui
                .add(button)
                .on_hover_text("Copy the file's relative path and line, e.g. src/main.c:345")
                .clicked()
            {
                command = Some(Command::CopyLineReference);
                ui.close();
            }
            return;
        }
        // The word or selection a highlight command would act on.
        let term = target.and_then(|(_, byte)| {
            let sel = st.sels.iter().find(|s| s.range().contains(&byte)).map_or(byte..byte, |s| s.range());
            highlights::term_at(lines.text, lines.ix, sel, byte)
        });
        let is_highlighted = term.as_ref().is_some_and(|t| highlighted.iter().any(|h| &h.term == t));
        const ITEMS: [Option<Command>; 12] = [
            Some(Command::GoToDefinition),
            Some(Command::FindReferences),
            Some(Command::ShowCallHierarchy),
            None, // separator
            Some(Command::RenameSymbol),
            Some(Command::CodeActions),
            None,
            Some(Command::ToggleHighlight),
            Some(Command::ClearHighlights),
            None,
            Some(Command::FileHistory),
            Some(Command::SelectionHistory),
        ];
        let selected = st.sels.iter().any(|s| !s.is_empty());
        for item in ITEMS {
            let Some(id) = item else {
                ui.separator();
                continue;
            };
            let entry = commands::entry(id);
            let label = match id {
                Command::GoToDefinition => "Go to definition",
                Command::FindReferences => "Find references",
                Command::ShowCallHierarchy => "Show call hierarchy",
                Command::RenameSymbol => "Rename symbol…",
                Command::CodeActions => "Quick fix…",
                Command::FileHistory => "File history",
                Command::SelectionHistory => "File history for selection",
                Command::ToggleHighlight if is_highlighted => "Remove highlight",
                Command::ToggleHighlight => "Highlight",
                Command::ClearHighlights => "Clear all highlights",
                _ => entry.title,
            };
            let button = egui::Button::new(label).shortcut_text(entry.shortcut_text(ui.ctx()));
            let enabled = target.is_some()
                && match id {
                    Command::SelectionHistory => selected,
                    Command::ToggleHighlight => term.is_some(),
                    Command::ClearHighlights => !highlighted.is_empty(),
                    _ => true,
                };
            if ui.add_enabled(enabled, button).clicked() {
                command = Some(id);
                ui.close();
            }
        }
    });
    // A click inside the selection keeps it (a quick fix for the selected code).
    if let (Some(_), Some((_, byte))) = (command, target)
        && !st.sels.iter().any(|s| !s.is_empty() && s.range().contains(&byte))
    {
        st.sels = vec![Sel::caret(byte)];
        st.preferred_x = None;
        st.history.seal();
    }
    if command.is_some() {
        resp.request_focus();
    }
    command
}
