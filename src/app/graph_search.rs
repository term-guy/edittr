//! Searching the commits of the Git graph: a bar like the editor's find bar.

use super::{background, ic, receive, tab_field};
use crate::git::{Commit, CommitRef};
use crate::graph::Graph;
use eframe::egui::{self, Key, Modifiers};
use regex::{Regex, RegexBuilder};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Weak};

/// What the caller does after drawing the bar.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum SearchAction {
    None,
    /// Select this row and scroll to it.
    Select(usize),
    /// Load older commits too: the search goes on when they are there.
    LoadMore,
}

/// What matches were searched for. A weak reference, so the bar never is the last owner of an
/// old graph: freeing a long history takes a while.
struct Target {
    graph: Weak<Graph>,
    query: String,
}

impl Target {
    fn is_of(&self, graph: &Arc<Graph>) -> bool {
        std::ptr::eq(self.graph.as_ptr(), Arc::as_ptr(graph))
    }
}

struct Running {
    target: Target,
    rx: Option<Receiver<Vec<usize>>>,
    /// The search gives up once this is dropped.
    _alive: Arc<()>,
}

#[derive(Default)]
pub(super) struct GraphSearch {
    open: bool,
    focus_query: bool,
    query: String,
    /// The last finished search: the matching rows, in order. Kept until the next one finishes.
    found: Option<(Target, Vec<usize>)>,
    running: Option<Running>,
    /// Go to the previous (true) or next match as soon as it is known.
    step: Option<bool>,
    /// The step asked for older commits, when this many were loaded.
    asked: Option<usize>,
    /// The widget with the focus in the last frame: egui drops the focus on Escape before the
    /// bar sees the key.
    had_focus: Option<egui::Id>,
}

impl GraphSearch {
    pub(super) fn open(&mut self) {
        self.open = true;
        self.focus_query = true;
    }

    pub(super) fn close(&mut self) {
        self.open = false;
        self.running = None;
        self.stop();
    }

    /// The matching rows of `graph`, in order: none while the bar is closed or only another
    /// graph was searched yet.
    pub(super) fn matches(&self, graph: &Arc<Graph>) -> &[usize] {
        match &self.found {
            Some((target, rows)) if self.open && target.is_of(graph) => rows,
            _ => &[],
        }
    }

    /// `more`: older commits exist that aren't loaded. `loading`: a history load is running.
    pub(super) fn ui(&mut self, ui: &mut egui::Ui, graph: &Arc<Graph>, selected: Option<usize>, more: bool, loading: bool) -> SearchAction {
        if !self.open {
            return SearchAction::None;
        }
        let id = ui.make_persistent_id("graph-search-query");
        // Escape belongs to a dialog, a menu or another field with the focus first.
        let escape = self.had_focus.is_none_or(|focused| focused == id)
            && !egui::Popup::is_any_open(ui.ctx())
            && ui.memory(|m| m.top_modal_layer().is_none());
        if escape && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            self.close();
            return SearchAction::None;
        }
        if std::mem::take(&mut self.focus_query) {
            tab_field::focus_all(ui.ctx(), id, &self.query);
        }
        // Before the field sees Enter and gives up the focus.
        if ui.memory(|m| m.has_focus(id)) {
            ui.input_mut(|i| {
                if i.consume_key(Modifiers::SHIFT, Key::Enter) {
                    self.step = Some(true);
                } else if i.consume_key(Modifiers::NONE, Key::Enter) {
                    self.step = Some(false);
                }
            });
        }

        let mut close = false;
        let mut action = SearchAction::None;
        ui.horizontal_wrapped(|ui| {
            let field = egui::TextEdit::singleline(&mut self.query)
                .id(id)
                .desired_width(190.0)
                .hint_text("Find commits");
            let field = ui.add(field).on_hover_text("Message, author, hash, branch or tag");
            if field.changed() {
                self.stop();
            }
            self.refresh(graph, ui.ctx());

            let ready = !self.query.trim().is_empty() && (more || self.found.as_ref().is_none_or(|(_, rows)| !rows.is_empty()));
            for (back, icon, tooltip) in [
                (true, ic::ARROW_UP, "Previous match (Shift+Enter)"),
                (false, ic::ARROW_DOWN, "Next match (Enter)"),
            ] {
                if ui
                    .add_enabled(ready, egui::Button::new(icon).small())
                    .on_hover_text(tooltip)
                    .clicked()
                {
                    self.step = Some(back);
                }
            }
            action = self.take_step(graph, selected, more, loading);
            if let Some(status) = self.status(graph, selected, more) {
                ui.weak(status);
            }
            close = ui.small_button(ic::X).on_hover_text("Close search (Esc)").clicked();
        });
        ui.separator();

        self.had_focus = ui.memory(|m| m.focused());
        if close {
            self.close();
            return SearchAction::None;
        }
        if action != SearchAction::None {
            // Show the new selection in the count, and notice a load that fails at once.
            ui.ctx().request_repaint();
        }
        action
    }

    fn stop(&mut self) {
        self.step = None;
        self.asked = None;
    }

    /// Takes the finished search, and starts one if the graph or the query is another.
    fn refresh(&mut self, graph: &Arc<Graph>, ctx: &egui::Context) {
        if self.query.trim().is_empty() {
            self.found = None;
            self.running = None;
            self.stop();
            return;
        }
        if let Some(running) = &mut self.running
            && let Some(rows) = receive(&mut running.rx)
        {
            self.found = self.running.take().map(|running| (running.target, rows));
        }
        let current = |target: &Target| target.is_of(graph) && target.query == self.query;
        if self.found.as_ref().is_some_and(|(target, _)| current(target)) {
            self.running = None;
        } else if !self.running.as_ref().is_some_and(|running| current(&running.target)) {
            let alive = Arc::new(());
            let (wanted, graph, query) = (Arc::downgrade(&alive), graph.clone(), self.query.clone());
            let target = Target {
                graph: Arc::downgrade(&graph),
                query: query.clone(),
            };
            let rx = background(ctx, move || find(&graph.commits, &query, || wanted.strong_count() > 0));
            self.running = Some(Running {
                target,
                rx: Some(rx),
                _alive: alive,
            });
        }
    }

    /// Does the pending step, if the matches it needs are known.
    fn take_step(&mut self, graph: &Arc<Graph>, selected: Option<usize>, more: bool, loading: bool) -> SearchAction {
        let (Some(back), None, Some((_, rows))) = (self.step, &self.running, &self.found) else {
            return SearchAction::None;
        };
        let row = if back {
            let before = selected.map_or(0, |selected| rows.partition_point(|&row| row < selected));
            before.checked_sub(1).map(|i| rows[i]).or(rows.last().copied())
        } else {
            let after = selected.map_or(0, |selected| rows.partition_point(|&row| row <= selected));
            rows.get(after).or(rows.first().filter(|_| !more)).copied()
        };
        if row.is_none() && more {
            if loading {
                return SearchAction::None;
            }
            // A load that brought nothing older failed: asking again would never end.
            let loaded = graph.commits.len();
            if self.asked.is_none_or(|before| loaded > before) {
                self.asked = Some(loaded);
                return SearchAction::LoadMore;
            }
        }
        self.stop();
        row.map_or(SearchAction::None, SearchAction::Select)
    }

    fn status(&self, graph: &Arc<Graph>, selected: Option<usize>, more: bool) -> Option<String> {
        if self.query.trim().is_empty() {
            return None;
        }
        // A step that stays pending though everything loaded was searched waits for older commits.
        if self.asked.is_some() || (self.step.is_some() && self.running.is_none()) {
            return Some("Searching older commits…".into());
        }
        let Some((target, rows)) = &self.found else {
            return Some("Finding…".into());
        };
        let plus = if more { "+" } else { "" };
        let current = selected
            .filter(|_| target.is_of(graph))
            .and_then(|row| rows.binary_search(&row).ok());
        Some(match (current, rows.len()) {
            (Some(i), n) => format!("{} of {n}{plus}", i + 1),
            (None, 0) if more => "No matches in the loaded commits".into(),
            (None, 0) => "No matches".into(),
            (None, 1) if !more => "1 match".into(),
            (None, n) => format!("{n}{plus} matches"),
        })
    }
}

/// The rows that have every word of `query`; gives up when no longer `wanted`.
fn find(commits: &[Commit], query: &str, wanted: impl Fn() -> bool) -> Vec<usize> {
    // Regular expressions ignore case without a lowercase copy of every message.
    let words: Result<Vec<_>, _> = query
        .split_whitespace()
        .map(|word| {
            let text = RegexBuilder::new(&regex::escape(word)).case_insensitive(true).build();
            text.map(|text| (word, text))
        })
        .collect();
    // Only a word far longer than any message is refused.
    let Ok(words) = words else { return Vec::new() };
    let rows = commits.iter().enumerate().take_while(|_| wanted());
    rows.filter(|(_, commit)| words.iter().all(|(word, text)| has_word(commit, word, text)))
        .map(|(row, _)| row)
        .collect()
}

fn has_word(commit: &Commit, word: &str, text: &Regex) -> bool {
    let in_ref = |reference: &CommitRef| match reference {
        CommitRef::Local { name, .. } | CommitRef::Remote(name) | CommitRef::Tag(name) | CommitRef::Other(name) => text.is_match(name),
        CommitRef::Head => text.is_match("HEAD"),
        CommitRef::SvnBase => false,
    };
    has_hash(&commit.hash, word) || text.is_match(&commit.message) || text.is_match(&commit.author) || commit.refs.iter().any(in_ref)
}

/// `word` starts the hash. Subversion's are "r123", found without the "r" as well.
fn has_hash(hash: &str, word: &str) -> bool {
    let starts = |hash: &str| hash.get(..word.len()).is_some_and(|start| start.eq_ignore_ascii_case(word));
    starts(hash) || hash.strip_prefix('r').is_some_and(starts)
}

#[cfg(test)]
mod tests {
    use super::super::commit_view::tests::TestDir;
    use super::*;
    use crate::git;
    use std::time::{Duration, Instant};

    fn commit(hash: &str, author: &str, message: &str, refs: Vec<CommitRef>) -> Commit {
        Commit {
            hash: hash.into(),
            short_hash: hash.chars().take(7).collect(),
            parents: Vec::new(),
            author: author.into(),
            date: "2026-01-01 00:00".into(),
            refs,
            subject: message.lines().next().unwrap_or_default().into(),
            message: message.into(),
        }
    }

    /// A graph with one commit per message.
    fn graph(messages: &[&str]) -> Arc<Graph> {
        let commits = messages.iter().enumerate();
        let commits = commits.map(|(i, message)| commit(&format!("{i:040x}"), "Author", message, Vec::new()));
        Arc::new(Graph::build(commits.collect()))
    }

    #[test]
    fn words_match_message_author_hash_and_refs_ignoring_case() {
        let branch = CommitRef::Local {
            name: "feature/Login".into(),
            head: false,
        };
        let commits = [
            commit("abc1230000", "Zoë Ünal", "Fix the parser\n\nCloses a BUG (1.5)", vec![branch]),
            commit("def4560000", "Bob", "Add abc123 notes", vec![CommitRef::Tag("v1.5".into())]),
            commit("0abc120000", "Bob", "Other", vec![CommitRef::Remote("origin/main".into())]),
        ];
        let rows = |query: &str| find(&commits, query, || true);
        assert_eq!(rows("FIX"), [0]);
        assert_eq!(rows("bug"), [0], "the body too");
        assert_eq!(rows("zoË üNAL"), [0]);
        assert_eq!(rows("ABC123"), [0, 1], "a hash prefix, or the text");
        assert_eq!(rows("0abc12"), [2]);
        assert_eq!(rows("c123"), [1], "not inside a hash");
        assert_eq!(rows("login"), [0]);
        assert_eq!(rows("1.5"), [0, 1]);
        assert_eq!(rows("1x5"), [] as [usize; 0], "not a pattern");
        assert_eq!(rows("origin bob"), [2], "each word anywhere");
        assert_eq!(rows("fix bob"), [] as [usize; 0]);
        assert_eq!(find(&commits, "bob", || false), [] as [usize; 0]);

        let commits = [
            commit("r123", "ann", "One", Vec::new()),
            commit("r45", "ann", "Two", vec![CommitRef::SvnBase]),
        ];
        for query in ["r123", "R123", "123"] {
            assert_eq!(find(&commits, query, || true), [0], "{query}");
        }
    }

    #[test]
    fn finds_commits_of_a_real_repository() {
        let dir = TestDir::new();
        let git = |args: &[&str]| git::run(&dir.0, args).unwrap();
        git(&["init", "-b", "main"]);
        git(&["config", "user.name", "Test Author"]);
        git(&["config", "user.email", "author@example.invalid"]);
        git(&["config", "commit.gpgsign", "false"]);
        git(&["config", "core.hooksPath", ".git/test-hooks"]);
        for message in ["First", "Second\n\nwith a Body", "Third"] {
            git(&["commit", "--allow-empty", "-m", message]);
        }
        git(&["tag", "v1.0", "HEAD~2"]);
        let commits = git::log(&dir.0, 10).unwrap();
        let row = |message: &str| commits.iter().position(|c| c.subject == message).unwrap();
        let rows = |query: &str| find(&commits, query, || true);
        assert_eq!(rows("body"), [row("Second")]);
        assert_eq!(rows("V1.0 test"), [row("First")]);
        assert_eq!(rows("main"), [row("Third")]);
        let second = &commits[row("Second")];
        assert_eq!(rows(&second.hash), [row("Second")]);
        assert_eq!(rows(&second.short_hash.to_uppercase()), [row("Second")]);
    }

    /// The bar as the Graph tab uses it: `Select` selects, `LoadMore` is counted.
    struct Bar {
        ctx: egui::Context,
        search: GraphSearch,
        graph: Arc<Graph>,
        selected: Option<usize>,
        more: bool,
        loading: bool,
        loads: usize,
        texts: Vec<String>,
    }

    impl Bar {
        fn new(messages: &[&str], more: bool) -> Self {
            let mut search = GraphSearch::default();
            search.open();
            Self {
                ctx: egui::Context::default(),
                search,
                graph: graph(messages),
                selected: None,
                more,
                loading: false,
                loads: 0,
                texts: Vec::new(),
            }
        }

        fn frame(&mut self, events: Vec<egui::Event>) {
            let input = egui::RawInput {
                events,
                ..Default::default()
            };
            let mut action = SearchAction::None;
            let mut output = self.ctx.run_ui(input, |ui| {
                action = self.search.ui(ui, &self.graph, self.selected, self.more, self.loading);
            });
            output.textures_delta.clear();
            let texts = output.shapes.iter().filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                _ => None,
            });
            self.texts = texts.collect();
            match action {
                SearchAction::None => {}
                SearchAction::Select(row) => self.selected = Some(row),
                SearchAction::LoadMore => {
                    assert!(!self.loading);
                    self.loading = true;
                    self.loads += 1;
                }
            }
        }

        /// Frames until the running search is done and its result shown.
        fn settle(&mut self) {
            let deadline = Instant::now() + Duration::from_secs(10);
            self.frame(vec![]);
            while self.search.running.is_some() {
                assert!(Instant::now() < deadline, "search did not finish");
                std::thread::sleep(Duration::from_millis(1));
                self.frame(vec![]);
            }
            self.frame(vec![]);
        }

        fn press(&mut self, key: Key, modifiers: Modifiers) {
            self.frame(vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            }]);
            self.settle();
        }

        fn enter(&mut self) {
            self.press(Key::Enter, Modifiers::NONE);
        }

        fn type_text(&mut self, text: &str) {
            self.frame(vec![egui::Event::Text(text.into())]);
            self.settle();
        }

        /// The load that was asked for ends, with these commits or failing.
        fn loaded(&mut self, messages: Option<&[&str]>, more: bool) {
            assert!(self.loading);
            if let Some(messages) = messages {
                self.graph = graph(messages);
                self.more = more;
            }
            self.loading = false;
            self.settle();
        }

        fn shows(&self, text: &str) -> bool {
            self.texts.iter().any(|t| t == text)
        }
    }

    #[test]
    fn enter_steps_from_the_selection_and_wraps_and_escape_closes() {
        let mut bar = Bar::new(&["fix a", "b", "fix c", "d", "fix e"], false);
        bar.selected = Some(1);
        bar.frame(vec![]);
        bar.type_text("FIX");
        assert_eq!(bar.search.query, "FIX", "the field has the focus");
        assert_eq!(bar.search.matches(&bar.graph), [0, 2, 4]);
        assert!(bar.search.matches(&graph(&["fix a"])).is_empty());
        assert!(bar.selected == Some(1) && bar.shows("3 matches"), "{:?}", bar.texts);

        bar.enter();
        assert!(bar.selected == Some(2) && bar.shows("2 of 3"), "{:?}", bar.texts);
        bar.enter();
        assert_eq!(bar.selected, Some(4));
        bar.enter();
        assert_eq!(bar.selected, Some(0), "wraps");
        bar.press(Key::Enter, Modifiers::SHIFT);
        assert_eq!(bar.selected, Some(4), "wraps back");
        bar.press(Key::Enter, Modifiers::SHIFT);
        assert_eq!(bar.selected, Some(2));

        bar.press(Key::Escape, Modifiers::NONE);
        assert!(!bar.search.open && bar.texts.is_empty());
        assert!(bar.search.matches(&bar.graph).is_empty());

        // Opened again: the last query, selected, so typing replaces it.
        bar.search.open();
        bar.settle();
        assert_eq!(bar.search.matches(&bar.graph), [0, 2, 4]);
        bar.type_text("b");
        assert_eq!(bar.search.query, "b");
        assert_eq!(bar.search.matches(&bar.graph), [1]);
        bar.type_text("zzz");
        bar.enter();
        assert!(bar.selected == Some(2) && bar.shows("No matches"), "{:?}", bar.texts);
        assert_eq!(bar.loads, 0);
    }

    #[test]
    fn escape_is_left_to_another_field_with_the_focus() {
        let mut bar = Bar::new(&["a"], false);
        bar.settle();
        let other = egui::Id::unique("other field");
        let escape = egui::Event::Key {
            key: Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        };
        let mut text = String::new();
        for events in [vec![], vec![], vec![escape]] {
            let input = egui::RawInput {
                events,
                ..Default::default()
            };
            let mut output = bar.ctx.run_ui(input, |ui| {
                bar.search.ui(ui, &bar.graph, None, false, false);
                ui.add(egui::TextEdit::singleline(&mut text).id(other));
                if ui.input(|i| i.events.is_empty()) {
                    ui.memory_mut(|m| m.request_focus(other));
                }
            });
            output.textures_delta.clear();
        }
        assert!(bar.search.open);
        // Nothing has the focus any more: now it closes the bar.
        bar.press(Key::Escape, Modifiers::NONE);
        assert!(!bar.search.open);
    }

    #[test]
    fn next_goes_on_in_older_commits_until_found_or_complete() {
        let mut bar = Bar::new(&["fix a", "b"], true);
        bar.frame(vec![]);
        bar.type_text("fix");
        assert!(bar.shows("1+ matches"), "{:?}", bar.texts);
        bar.enter();
        assert!(bar.selected == Some(0) && bar.shows("1 of 1+"), "{:?}", bar.texts);
        bar.enter();
        assert_eq!((bar.selected, bar.loads), (Some(0), 1));
        assert!(bar.shows("Searching older commits…"), "{:?}", bar.texts);

        // Still loading: the cached history comes first, and isn't longer.
        bar.graph = graph(&["fix a", "b"]);
        bar.settle();
        assert_eq!((bar.selected, bar.loads), (Some(0), 1));
        // Nothing in the next commits either, then a match.
        bar.loaded(Some(&["fix a", "b", "c", "d"]), true);
        assert_eq!((bar.selected, bar.loads), (Some(0), 2));
        bar.loaded(Some(&["fix a", "b", "c", "d", "e", "fix f"]), true);
        assert_eq!((bar.selected, bar.loads), (Some(5), 2));
        assert!(bar.shows("2 of 2+"), "{:?}", bar.texts);
        // Complete, without another match: wraps around.
        bar.enter();
        bar.loaded(Some(&["fix a", "b", "c", "d", "e", "fix f", "g"]), false);
        assert_eq!((bar.selected, bar.loads), (Some(0), 3));
        assert!(bar.shows("1 of 2"), "{:?}", bar.texts);
    }

    #[test]
    fn older_commits_are_searched_when_nothing_matches_and_a_failed_load_stops() {
        for modifiers in [Modifiers::NONE, Modifiers::SHIFT] {
            let mut bar = Bar::new(&["a", "b"], true);
            bar.frame(vec![]);
            bar.type_text("fix");
            assert!(bar.loads == 0 && bar.shows("No matches in the loaded commits"), "{:?}", bar.texts);
            bar.press(Key::Enter, modifiers);
            assert_eq!(bar.loads, 1);
            bar.loaded(None, true);
            bar.settle();
            assert_eq!((bar.selected, bar.loads), (None, 1), "stops");
            assert!(bar.shows("No matches in the loaded commits"), "{:?}", bar.texts);
            // Enter tries again.
            bar.press(Key::Enter, modifiers);
            assert_eq!(bar.loads, 2);
            bar.loaded(Some(&["a", "b", "fix c"]), true);
            assert_eq!((bar.selected, bar.loads), (Some(2), 2));
        }
    }

    #[test]
    fn escape_or_another_query_cancels_the_search_in_older_commits() {
        for escape in [true, false] {
            let mut bar = Bar::new(&["a", "b"], true);
            bar.frame(vec![]);
            bar.type_text("fix");
            bar.enter();
            assert_eq!(bar.loads, 1);
            if escape {
                bar.press(Key::Escape, Modifiers::NONE);
            } else {
                bar.type_text("e");
            }
            bar.loaded(Some(&["a", "b", "fixed c"]), true);
            assert_eq!((bar.selected, bar.loads), (None, 1));
            assert_eq!(bar.search.open, !escape);
        }
    }

    #[test]
    fn a_newer_query_supersedes_a_running_search() {
        let mut bar = Bar::new(&["ab", "a"], false);
        bar.frame(vec![]);
        bar.frame(vec![egui::Event::Text("a".into())]);
        bar.frame(vec![egui::Event::Text("b".into())]);
        bar.settle();
        assert_eq!(bar.search.matches(&bar.graph), [0]);
        // Emptied: no matches, and Enter does nothing.
        bar.search.open();
        bar.frame(vec![]);
        bar.press(Key::Backspace, Modifiers::NONE);
        bar.enter();
        assert!(bar.search.query.is_empty() && bar.search.matches(&bar.graph).is_empty());
        assert_eq!((bar.selected, bar.loads), (None, 0));
    }
}
