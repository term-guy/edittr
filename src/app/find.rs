use super::{App, Doc, Instant, Tab, background, ic, receive, toggle};
use crate::{replace, search};
use eframe::egui::{self, Key, Modifiers};
use std::ops::Range;
use std::sync::{Arc, mpsc::Receiver};

const QUERY: &str = "file-find-query";
const REPLACEMENT: &str = "file-find-replacement";

struct Target {
    id: u64,
    version: u64,
    opts: search::Options,
}

impl Target {
    fn is_current(&self, doc: &Doc, opts: &search::Options) -> bool {
        self.id == doc.id && self.version == doc.version && &self.opts == opts
    }
}

type Matches = Result<replace::Matches, String>;
type FindResult = (Target, Matches);
type EditResult = (Target, Result<Option<replace::Edit>, String>);

#[derive(Default)]
pub(super) struct Find {
    open: bool,
    replacing: bool,
    focus_query: bool,
    restore_focus: Option<egui::Id>,
    opts: search::Options,
    replacement: String,
    cache: Option<FindResult>,
    rendered_version: u64,
    match_rx: Option<Receiver<FindResult>>,
    edit_rx: Option<Receiver<EditResult>>,
    current: usize,
    reveal_from: Option<(u64, usize)>,
    pending_step: Option<bool>,
}

impl App {
    pub(super) fn show_find(&mut self, replacing: bool) {
        // The split editor has its own find bar, for its own view of the file.
        if let Some(si) = self.split.filter(|_| self.split_focused) {
            let same = si == self.active;
            let Some(Tab::File(doc)) = self.tabs.get_mut(si) else { return };
            if same {
                doc.swap_view();
            }
            self.split_find.open_for(doc, replacing);
            if same {
                doc.swap_view();
            }
            return;
        }
        // A comparison finds in its focused pane (or the inline patch); the working copy of an
        // editable one is the file's own document (below).
        if let Some(Tab::Diff(d)) = self.tabs.get_mut(self.active) {
            if let Some(doc) = d.find_target() {
                self.find.open_for(doc, false);
                return;
            }
            if !self.is_live_diff(self.active) {
                return;
            }
        }
        // A commit's or a stash's changes in their own views; a very large file's own find.
        match self.tabs.get_mut(self.active) {
            Some(Tab::Graph) => return self.graph_find(),
            Some(Tab::Stash(view)) => return view.detail.open_find(),
            Some(Tab::Large(view)) => {
                view.focus_find = true;
                return;
            }
            Some(Tab::Hex(view)) => return view.open_find(),
            _ => {}
        }
        let doc_tab = if self.is_live_diff(self.active) {
            self.live_diff_doc(self.active)
        } else {
            Some(self.active)
        };
        let Some(Tab::File(doc)) = doc_tab.and_then(|i| self.tabs.get(i)) else {
            return;
        };
        self.find.open_for(doc, replacing);
    }

    pub(super) fn poll_find_edit(&mut self) {
        for (find, shown) in [(&mut self.find, Some(self.active)), (&mut self.split_find, self.split)] {
            let Some((target, result)) = receive(&mut find.edit_rx) else {
                continue;
            };
            let edit = match result {
                Ok(Some(edit)) => edit,
                Ok(None) => continue,
                Err(error) => {
                    self.message = error;
                    continue;
                }
            };
            let Some((index, Tab::File(doc))) = self
                .tabs
                .iter_mut()
                .enumerate()
                .find(|(_, tab)| matches!(tab, Tab::File(d) if d.id == target.id))
            else {
                continue;
            };
            if doc.version != target.version {
                self.message = "Document changed while replacing. Run replace again.".into();
                continue;
            }
            if shown == Some(index) && find.open && find.opts == target.opts {
                find.reveal_from = edit.next.map(|pos| (doc.id, pos));
            }
            apply_text(doc, edit.text, edit.char_len);
        }
    }

    pub(super) fn find_matches(&self) -> Option<Arc<Vec<Range<usize>>>> {
        let Some(Tab::File(doc)) = self.tabs.get(self.active) else {
            return None;
        };
        self.find.byte_matches(doc)
    }
}

impl Find {
    /// Opens the bar on `doc` (with its selection as the query).
    pub(super) fn open_for(&mut self, doc: &Doc, replacing: bool) {
        if let Some(text) = doc.selected_text() {
            self.opts.query = if self.opts.regex { regex::escape(&text) } else { text };
        }
        self.open = true;
        self.replacing = replacing && !doc.read_only;
        self.focus_query = true;
        self.reveal_from = Some((doc.id, doc.cursor.min(doc.anchor)));
    }

    #[cfg(feature = "tour")]
    pub(super) fn close_for_tour(&mut self) {
        self.open = false;
    }

    #[cfg(feature = "tour")]
    pub(super) fn set_query_for_tour(&mut self, query: &str) {
        self.opts.query = query.into();
        self.replacement = "track".into();
    }

    fn current_matches(&self, doc: &Doc) -> Option<&replace::Matches> {
        let (target, result) = self.cache.as_ref()?;
        if !self.open || !target.is_current(doc, &self.opts) {
            return None;
        }
        result.as_ref().ok()
    }

    fn matches(&self, doc: &Doc) -> Option<&[Range<usize>]> {
        Some(&self.current_matches(doc)?.chars)
    }

    pub(super) fn byte_matches(&self, doc: &Doc) -> Option<Arc<Vec<Range<usize>>>> {
        Some(Arc::clone(&self.current_matches(doc)?.bytes))
    }

    pub(super) fn bar(&mut self, ui: &mut egui::Ui, doc: &mut Doc, dialog_open: bool) {
        let finished = receive(&mut self.match_rx);
        if !self.open {
            return;
        }
        // Read-only text (comparisons, old versions): find only.
        self.replacing &= !doc.read_only;
        if !dialog_open && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            self.close(doc, ui.ctx());
            return;
        }
        if let Some((target, result)) = finished
            && target.is_current(doc, &self.opts)
        {
            self.update_cache(doc, (target, result));
        }

        self.rendered_version = doc.version;
        let query_id = ui.make_persistent_id(QUERY);
        let replace_id = ui.make_persistent_id(REPLACEMENT);
        let focus = ui
            .memory(|m| m.focused())
            .filter(|id| *id == query_id || (self.replacing && *id == replace_id));
        let step = |key| {
            ui.input_mut(|i| {
                if i.consume_key(Modifiers::SHIFT, key) {
                    Some(true)
                } else {
                    i.consume_key(Modifiers::NONE, key).then_some(false)
                }
            })
        };
        if !dialog_open && self.edit_rx.is_none() {
            self.pending_step = step(Key::F3).or_else(|| focus.and_then(|_| step(Key::Enter))).or(self.pending_step);
        }

        // Tab moves from the find box to the replace box (Shift+Tab back), instead of
        // through the option toggles in between.
        if self.replacing && !dialog_open {
            let tab = ui.input(|i| {
                let pressed = |m: Modifiers| {
                    i.events
                        .iter()
                        .any(|e| matches!(e, egui::Event::Key { key: Key::Tab, pressed: true, modifiers, .. } if *modifiers == m))
                };
                (pressed(Modifiers::NONE), pressed(Modifiers::SHIFT))
            });
            let target = match (focus, tab) {
                (Some(id), (true, _)) if id == query_id => Some(replace_id),
                (Some(id), (_, true)) if id == replace_id => Some(query_id),
                _ => None,
            };
            if let Some(id) = target {
                ui.memory_mut(|m| {
                    m.move_focus(egui::FocusDirection::None);
                    m.request_focus(id);
                });
            }
        }

        let mut close = false;
        ui.horizontal_wrapped(|ui| {
            if !doc.read_only {
                let caret = if self.replacing { ic::CARET_DOWN } else { ic::CARET_RIGHT };
                toggle(ui, &mut self.replacing, caret, "Toggle replace");
            }
            let mut query = super::tab_field::show(ui, query_id, &mut self.opts.query, |field| {
                field.desired_width(190.0).hint_text("Find")
            });
            if std::mem::take(&mut self.focus_query) {
                use egui::text::{CCursor, CCursorRange};
                query.state.cursor.set_char_range(Some(CCursorRange::two(
                    CCursor::new(0),
                    CCursor::new(self.opts.query.chars().count()),
                )));
                query.state.store(ui.ctx(), query_id);
                query.response.request_focus();
                self.restore_focus = Some(query_id);
            }
            let changed = query.response.changed()
                | toggle_option(ui, &mut self.opts.match_case, "Aa", "Match case")
                | toggle_option(ui, &mut self.opts.whole_word, "ab", "Match whole word")
                | toggle_option(ui, &mut self.opts.regex, ".*", "Use regular expression")
                | toggle_option(ui, &mut self.opts.skip_comments, "//", super::SKIP_COMMENTS_TIP);
            if changed {
                self.reveal_from = Some((doc.id, doc.cursor.min(doc.anchor)));
            }
            self.refresh(doc, ui.ctx());
            self.navigate(doc);

            let ready = self.matches(doc).is_some_and(|matches| !matches.is_empty()) && self.edit_rx.is_none();
            for (back, icon, tooltip) in [
                (true, ic::ARROW_UP, "Previous match (Shift+Enter / Shift+F3)"),
                (false, ic::ARROW_DOWN, "Next match (Enter / F3)"),
            ] {
                if ui
                    .add_enabled(ready, egui::Button::new(icon).small())
                    .on_hover_text(tooltip)
                    .clicked()
                {
                    self.pending_step = Some(back);
                    self.navigate(doc);
                }
            }
            match self.cache.as_ref() {
                Some((_, Ok(result))) => {
                    let matches = &result.chars;
                    let current = if matches.is_empty() { 0 } else { self.current + 1 };
                    ui.weak(format!("{current} of {}", matches.len()));
                }
                Some((_, Err(err))) => {
                    ui.colored_label(ui.visuals().error_fg_color, err);
                }
                None => {
                    ui.weak("Finding…");
                }
            }
            close = ui.small_button(ic::X).on_hover_text("Close find (Esc)").clicked();
        });

        if self.replacing {
            ui.horizontal_wrapped(|ui| {
                super::tab_field::show(ui, replace_id, &mut self.replacement, |field| {
                    field.desired_width(190.0).hint_text("Replace")
                });
                let ready = self.matches(doc).is_some_and(|matches| !matches.is_empty()) && self.edit_rx.is_none();
                let one = ui.add_enabled(ready, egui::Button::new("Replace")).clicked();
                let all = ui.add_enabled(ready, egui::Button::new("Replace all")).clicked();
                if one || all {
                    self.start_edit(doc, ui.ctx(), one.then_some(self.current));
                    self.refresh(doc, ui.ctx());
                    self.navigate(doc);
                }
                if self.edit_rx.is_some() {
                    ui.weak("Replacing…");
                }
            });
        }

        if close {
            self.close(doc, ui.ctx());
        } else if doc.goto.is_some() {
            ui.ctx().request_repaint();
            self.restore_focus = self.restore_focus.or_else(|| {
                ui.memory(|m| m.focused())
                    .filter(|id| *id == query_id || (self.replacing && *id == replace_id))
                    .or(focus)
            });
        }
        ui.separator();
    }

    fn close(&mut self, doc: &mut Doc, ctx: &egui::Context) {
        self.open = false;
        self.cache = None;
        self.reveal_from = None;
        self.pending_step = None;
        self.restore_focus = None;
        doc.goto.get_or_insert((doc.cursor, doc.anchor));
        ctx.request_repaint();
    }

    pub(super) fn after_editor(&mut self, ui: &egui::Ui, doc: &Doc) {
        if self.open && self.rendered_version != doc.version {
            ui.ctx().request_repaint();
        }
        // Revealing a selection asks the editor for focus. Keep typing in the bar
        // if the user was already there.
        if let Some(id) = self.restore_focus.take() {
            ui.memory_mut(|m| m.request_focus(id));
        }
    }

    fn refresh(&mut self, doc: &Doc, ctx: &egui::Context) {
        if self.cache.as_ref().is_some_and(|(target, _)| target.is_current(doc, &self.opts)) {
            return;
        }
        self.cache = None;
        if self.match_rx.is_some() && !self.opts.query.is_empty() && replace::needs_background(&doc.text) {
            return;
        }
        let target = Target {
            id: doc.id,
            version: doc.version,
            opts: self.opts.clone(),
        };
        if !self.opts.query.is_empty() && replace::needs_background(&doc.text) {
            let (text, lang) = (doc.text.clone(), doc.lang.clone());
            self.match_rx = Some(background(ctx, move || {
                let matches = replace::find(&text, &target.opts, &lang);
                (target, matches)
            }));
        } else {
            let matches = replace::find(&doc.text, &self.opts, &doc.lang);
            self.update_cache(doc, (target, matches));
        }
    }

    fn update_cache(&mut self, doc: &Doc, result: FindResult) {
        self.current = match &result.1 {
            Ok(matches) => match_at(&matches.chars, doc.cursor.min(doc.anchor)),
            Err(_) => 0,
        };
        self.cache = Some(result);
    }

    fn navigate(&mut self, doc: &mut Doc) {
        let Some(matches) = self.matches(doc) else {
            if self.cache.is_some() {
                self.pending_step = None;
            }
            return;
        };
        let from = self.reveal_from.filter(|(id, _)| *id == doc.id).map(|(_, pos)| pos);
        let step = self.pending_step;
        if matches.is_empty() {
            self.reveal_from = None;
            self.pending_step = None;
            return;
        }
        let mut index = from.map_or(self.current, |pos| match_at(matches, pos));
        if let Some(back) = step {
            index = if back {
                (index + matches.len() - 1) % matches.len()
            } else {
                (index + 1) % matches.len()
            };
        }
        if from.is_some() || step.is_some() {
            let range = &matches[index];
            doc.goto = Some((range.start, range.end));
            doc.goto_keeps_focus = true;
            self.current = index;
            self.reveal_from = None;
            self.pending_step = None;
        }
    }

    fn start_edit(&mut self, doc: &mut Doc, ctx: &egui::Context, index: Option<usize>) {
        if replace::needs_background(&doc.text) {
            let target = Target {
                id: doc.id,
                version: doc.version,
                opts: self.opts.clone(),
            };
            let (text, replacement, lang) = (doc.text.clone(), self.replacement.clone(), doc.lang.clone());
            self.edit_rx = Some(background(ctx, move || {
                let result = replace::document_edit(&text, &target.opts, &replacement, index, &lang);
                (target, result)
            }));
        } else {
            let result = replace::document_edit(&doc.text, &self.opts, &self.replacement, index, &doc.lang);
            if let Ok(Some(edit)) = result {
                self.reveal_from = edit.next.map(|pos| (doc.id, pos));
                apply_text(doc, edit.text, edit.char_len);
            }
        }
    }
}

fn match_at(matches: &[Range<usize>], pos: usize) -> usize {
    let index = matches.partition_point(|range| range.start < pos && range.end <= pos);
    if index == matches.len() { 0 } else { index }
}

fn toggle_option(ui: &mut egui::Ui, on: &mut bool, label: &str, tip: &str) -> bool {
    let was_on = *on;
    toggle(ui, on, label, tip);
    was_on != *on
}

pub(super) fn apply_text(doc: &mut Doc, text: String, char_len: usize) {
    if doc.text != text {
        doc.text = text;
        doc.cursor = doc.cursor.min(char_len);
        doc.anchor = doc.anchor.min(char_len);
        doc.goto = doc.goto.map(|(a, b)| (a.min(char_len), b.min(char_len)));
        doc.version += 1;
        doc.edited_at = Some(Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::Command;
    use std::path::Path;
    use std::time::Duration;

    fn test_doc(text: String) -> Doc {
        Doc::new(42, Path::new("find.txt"), text, false, Default::default(), 4)
    }

    fn cache_matches(find: &mut Find, doc: &Doc, query: &str) {
        find.open = true;
        find.opts.query = query.into();
        let target = Target {
            id: doc.id,
            version: doc.version,
            opts: find.opts.clone(),
        };
        find.update_cache(doc, (target, replace::find(&doc.text, &find.opts, &doc.lang)));
    }

    #[test]
    fn cached_byte_marks_cover_unicode_and_invalidate() {
        let mut doc = test_doc("é🦀a é🦀a".into());
        let mut find = Find::default();
        cache_matches(&mut find, &doc, "é🦀");
        assert_eq!(&**find.byte_matches(&doc).as_ref().unwrap(), &[0..6, 8..14]);
        let cached = find.byte_matches(&doc).unwrap();
        assert!(Arc::ptr_eq(&cached, &find.byte_matches(&doc).unwrap()));
        doc.version += 1;
        assert!(find.byte_matches(&doc).is_none());
        cache_matches(&mut find, &doc, "a");
        assert_eq!(&**find.byte_matches(&doc).as_ref().unwrap(), &[6..7, 14..15]);
        find.opts.query = "changed".into();
        assert!(find.byte_matches(&doc).is_none());
    }

    #[test]
    fn cached_byte_marks_keep_matches_after_ten_thousand() {
        let doc = test_doc("é ".repeat(10_002));
        let mut find = Find::default();
        cache_matches(&mut find, &doc, "é");
        let marks = find.byte_matches(&doc).unwrap();
        assert_eq!(marks.len(), 10_002);
        assert_eq!(marks[10_001], 30_003..30_005);
    }

    #[test]
    #[ignore = "release-mode timing benchmark"]
    fn benchmark_cached_byte_marks() {
        use crate::editor::buffer::LineIndex;
        use std::hint::black_box;
        let doc = test_doc("é needle\n".repeat(20_000));
        let matches: Vec<_> = (0..20_000).map(|i| i * 9 + 2..i * 9 + 8).collect();
        let ix = LineIndex::new(&doc.text);
        let start = Instant::now();
        for _ in 0..100 {
            let old: Vec<_> = matches
                .iter()
                .take(10_000)
                .map(|r| ix.char_to_byte(&doc.text, r.start)..ix.char_to_byte(&doc.text, r.end))
                .collect();
            black_box(old);
        }
        let old_time = start.elapsed();
        let mut find = Find::default();
        let start = Instant::now();
        cache_matches(&mut find, &doc, "needle");
        let build_time = start.elapsed();
        let start = Instant::now();
        for _ in 0..100 {
            black_box(find.byte_matches(&doc));
        }
        eprintln!(
            "100 old conversions: {old_time:?}; cache build: {build_time:?}; 100 cached accesses: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn split_replacement_completes_after_focus_moves_and_rejects_stale_edits() {
        let ctx = egui::Context::default();
        let cc = eframe::CreationContext::_new_kittest(ctx.clone());
        let (writer, worker) = crate::settings::SettingsWriter::start();
        let startup = crate::session::Startup {
            root: None,
            file: None,
            restore: false,
            window: Default::default(),
        };
        let mut app = App::new(&cc, startup, Default::default(), writer, None);
        app.new_untitled();
        let text = format!("needle{}", " ".repeat(2 * 1024 * 1024));
        app.add_file_tab(Path::new("split.txt"), text, false, Default::default());
        app.show_in_split(1);
        app.split_focused = true;
        app.run_command(Command::Replace);
        assert!(app.split_find.open && !app.find.open);
        for stale in [false, true] {
            let Tab::File(doc) = &mut app.tabs[1] else { panic!() };
            app.split_find.opts.query = if stale { "done" } else { "needle" }.into();
            app.split_find.replacement = "done!".into();
            app.split_find.start_edit(doc, &ctx, Some(0));
            assert!(app.split_find.edit_rx.is_some());
            if stale {
                doc.version += 1;
                doc.text.push('x');
            }
            app.split_focused = false;
            let until = Instant::now() + Duration::from_secs(5);
            while app.split_find.edit_rx.is_some() {
                app.poll_find_edit();
                assert!(Instant::now() < until);
                std::thread::sleep(Duration::from_millis(1));
            }
            let Tab::File(doc) = &app.tabs[1] else { panic!() };
            assert!(doc.text.starts_with("done! "));
            assert_eq!(app.split_find.reveal_from, Some((doc.id, 5)));
            if stale {
                assert!(doc.text.ends_with('x'));
                assert!(app.message.contains("changed while replacing"));
            }
        }
        assert!(matches!(&app.tabs[0], Tab::File(doc) if doc.text.is_empty()));
        drop(app);
        worker.join().unwrap();
    }
}
