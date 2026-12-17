//! Per-window activity and recent status messages. Never persist paths or command output.
use super::*;
use std::collections::VecDeque;

const HISTORY_LIMIT: usize = 30;

#[derive(Default)]
pub(super) struct Activity {
    pub(super) open: bool,
    history: VecDeque<String>,
    last: String,
}

impl Activity {
    pub(super) fn observe(&mut self, message: &str) {
        if self.last == message {
            return;
        }
        self.last.clear();
        self.last.push_str(message);
        // Progress belongs in the live list, not in the list of outcomes.
        if message.trim().is_empty() || message.ends_with('…') {
            return;
        }
        self.history.push_front(message.to_owned());
        self.history.truncate(HISTORY_LIMIT);
    }

    pub(super) fn show(&mut self, ctx: &egui::Context, jobs: &[(String, Option<String>)], message: &mut String, search: &mut SearchState) {
        if !self.open {
            return;
        }
        let mut open = true;
        egui::Window::new("Activity and notifications")
            .id(egui::Id::unique("activity_history"))
            .default_width(410.0)
            .default_pos(ctx.content_rect().left_bottom() - egui::vec2(-12.0, 440.0))
            .open(&mut open)
            .collapsible(false)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .max_height((ctx.content_rect().height() * 0.6).min(380.0))
                    .show(ui, |ui| {
                        ui.strong("Running");
                        if jobs.is_empty() {
                            ui.weak("No background tasks");
                        }
                        for (label, detail) in jobs {
                            ui.label(label);
                            if let Some(detail) = detail.as_deref().filter(|s| !s.is_empty()) {
                                ui.weak(detail);
                            }
                        }
                        if search.rx.is_some() && ui.small_button("Cancel search").clicked() {
                            search.cancel_search();
                            *message = format!("Search cancelled after {} matches", search.total);
                            self.observe(message);
                        }
                        ui.separator();
                        ui.horizontal(|ui| {
                            ui.strong("Recent notifications");
                            if !self.history.is_empty() && ui.small_button("Clear all").clicked() {
                                self.history.clear();
                                message.clear();
                                self.last.clear();
                            }
                        });
                        if self.history.is_empty() {
                            ui.weak("No notifications");
                        }
                        let mut remove = None;
                        for (index, text) in self.history.iter().enumerate() {
                            ui.horizontal_top(|ui| {
                                if icon_button(ui, ic::X).on_hover_text("Dismiss").clicked() {
                                    remove = Some(index);
                                }
                                ui.add(egui::Label::new(text).wrap().selectable(true));
                            });
                        }
                        if let Some(index) = remove
                            && self.history.remove(index).as_deref() == Some(message.as_str())
                            && index == 0
                        {
                            message.clear();
                            self.last.clear();
                        }
                    });
            });
        self.open = open;
    }
}

impl SearchState {
    fn cancel_search(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        self.rx = None;
        // Keep the rows navigable, but never allow replacement on a partial search.
        self.error = Some(format!(
            "Search cancelled. {} partial results. Run search again to replace.",
            self.total
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn history_is_bounded_and_coalesces_unchanged_status() {
        let mut activity = Activity::default();
        activity.observe("Working…");
        for n in 0..40 {
            let msg = format!("Result {n}");
            activity.observe(&msg);
            activity.observe(&msg);
        }
        assert_eq!(activity.history.len(), HISTORY_LIMIT);
        assert_eq!(activity.history.front().unwrap(), "Result 39");
        assert_eq!(activity.history.back().unwrap(), "Result 10");
    }
    #[test]
    fn cancelling_search_stops_the_worker_and_preserves_partial_count() {
        let mut state = SearchState {
            total: 3,
            rx: Some(channel().1),
            ..Default::default()
        };
        let worker = state.cancel.clone();
        state.cancel_search();
        assert!(worker.load(Ordering::Relaxed));
        assert!(state.rx.is_none() && state.error.is_some());
        assert_eq!(state.total, 3);
    }
}
