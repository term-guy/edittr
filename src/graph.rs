//! Git graph: assigns each commit a lane and draws edges between rows.

use crate::git::{Commit, CommitRef};
use crate::icons as ic;
use eframe::egui::{self, Color32, Pos2, Rect, Sense, Stroke, Vec2};
use std::collections::HashMap;
use std::sync::Arc;

/// A line passing between two rows: the commit it leads to, in the color of its branch.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Lane {
    target: usize,
    color: u8,
}

pub struct Row {
    pub col: usize,
    color: u8,
    /// The lanes below this row (and so above the next one).
    after: Vec<Option<Lane>>,
}

pub struct Graph {
    pub commits: Vec<Commit>,
    pub rows: Vec<Row>,
    /// Older commits exist that aren't loaded.
    pub more: bool,
    /// The commit that is checked out, if loaded.
    head: Option<usize>,
    /// Characters of the longest short hash.
    hash_chars: usize,
}

const PALETTE: [Color32; 8] = [
    Color32::from_rgb(0x4e, 0x9a, 0xf0),
    Color32::from_rgb(0xe0, 0x6c, 0x75),
    Color32::from_rgb(0x98, 0xc3, 0x79),
    Color32::from_rgb(0xe5, 0xc0, 0x7b),
    Color32::from_rgb(0xc6, 0x78, 0xdd),
    Color32::from_rgb(0x56, 0xb6, 0xc2),
    Color32::from_rgb(0xd1, 0x9a, 0x66),
    Color32::from_rgb(0xab, 0xb2, 0xbf),
];

/// The color kept for the main branch.
const MAIN_COLOR: u8 = 0;
/// Lanes with a column of their own; any more share the last one, or they'd cover the subjects.
const MAX_COLUMNS: usize = 24;
const LANE_WIDTH: f32 = 14.0;

fn lane_color(color: u8) -> Color32 {
    PALETTE[usize::from(color) % PALETTE.len()]
}

/// Commit subjects: between egui's normal text (dim gray in the dark theme) and its strong text.
pub(crate) fn primary_text_color(vis: &egui::Visuals) -> Color32 {
    vis.text_color()
        .lerp_to_gamma(vis.strong_text_color(), if vis.dark_mode { 0.6 } else { 0.5 })
}

/// Author, date and hash: softer than the subject, still at least 4.5:1 against the background.
pub(crate) fn secondary_text_color(vis: &egui::Visuals) -> Color32 {
    if vis.dark_mode {
        vis.text_color().lerp_to_gamma(vis.strong_text_color(), 0.25)
    } else {
        vis.text_color().lerp_to_gamma(vis.weak_text_color(), 0.4)
    }
}

/// The branches of the history: which one each commit is on, and the color each would like.
struct Branches {
    of: Vec<usize>,
    colors: Vec<u8>,
}

impl Branches {
    /// A commit is on the branch that reaches it through first parents. The main branch takes its
    /// commits first, then the other branches and tags from the newest, then what has no name.
    fn find(commits: &[Commit], index: &HashMap<&str, usize>) -> Self {
        const NONE: usize = usize::MAX;
        let default = default_branch(commits);
        let is_main = |name: &str| default.map_or(matches!(name, "main" | "master" | "trunk"), |default| name == default);
        let mut tips: Vec<(u8, usize, &str)> = Vec::new();
        for (row, commit) in commits.iter().enumerate() {
            tips.extend(commit.refs.iter().filter_map(|reference| match reference {
                CommitRef::Local { name, .. } => Some((if is_main(name) { 0 } else { 2 }, row, name.as_str())),
                CommitRef::Remote(name) => {
                    let name = reference.on_origin().unwrap_or(name);
                    Some((if is_main(name) { 1 } else { 3 }, row, name))
                }
                CommitRef::Tag(_) | CommitRef::Head | CommitRef::SvnBase | CommitRef::Other(_) => None,
            }));
        }
        tips.sort_by_key(|&(rank, row, _)| (rank, row));
        let has_main = tips.first().is_some_and(|&(rank, ..)| rank < 2);

        let mut branches = Self {
            of: vec![NONE; commits.len()],
            colors: Vec::new(),
        };
        // A branch is the same one here and on origin, also where only one of them has the commits.
        let mut by_name: HashMap<&str, usize> = HashMap::new();
        let named = tips.into_iter().map(|(rank, row, name)| (row, name, rank < 2));
        let unnamed = commits.iter().enumerate().map(|(row, commit)| (row, commit.hash.as_str(), false));
        for (tip, name, main) in named.chain(unnamed) {
            let mut next = Some(tip).filter(|&row| branches.of[row] == NONE);
            if next.is_none() {
                continue;
            }
            let branch = *by_name.entry(name).or_insert(branches.colors.len());
            if branch == branches.colors.len() {
                branches.colors.push(if main {
                    MAIN_COLOR
                } else {
                    let first = u32::from(has_main);
                    // FNV-1a: a name gets the same color whatever else is in the history.
                    let hash = name
                        .bytes()
                        .fold(0x811c_9dc5_u32, |h, b| (h ^ u32::from(b)).wrapping_mul(0x0100_0193));
                    (first + hash % (PALETTE.len() as u32 - first)) as u8
                });
            }
            while let Some(row) = next {
                branches.of[row] = branch;
                next = commits[row]
                    .parents
                    .first()
                    .and_then(|parent| index.get(parent.as_str()).copied())
                    .filter(|&parent| branches.of[parent] == NONE);
            }
        }
        branches
    }
}

/// The branch a remote's HEAD points to: the label only says on which commit that is.
fn default_branch(commits: &[Commit]) -> Option<&str> {
    let remote_head = |r: &CommitRef| matches!(r, CommitRef::Other(name) if name.ends_with("/HEAD"));
    let commit = commits.iter().find(|commit| commit.refs.iter().any(remote_head))?;
    let mut names = commit.refs.iter().filter_map(|reference| match reference {
        CommitRef::Remote(name) => name.split_once('/').map(|(_, name)| name),
        _ => None,
    });
    let first = names.next()?;
    std::iter::once(first)
        .chain(names)
        .find(|name| matches!(*name, "main" | "master" | "trunk"))
        .or(Some(first))
}

/// What the list shows besides the commits.
#[derive(Default)]
pub struct View<'a> {
    pub selected: Option<usize>,
    /// The commit compared with the selected one.
    pub compared: Option<usize>,
    /// Text of the row above the commits for changes that aren't committed.
    pub uncommitted: Option<&'a str>,
    /// Rows found by a search, sorted.
    pub found: &'a [usize],
    /// Scroll to the selected commit.
    pub reveal: bool,
    /// The keyboard is free for the list even if it isn't focused.
    pub keyboard: bool,
}

#[derive(Debug, Default, PartialEq)]
pub struct Output {
    pub selected: Option<usize>,
    /// Compare this commit with the selected one.
    pub compare: Option<usize>,
    pub open_changes: bool,
    /// The end of the loaded commits is close.
    pub near_end: bool,
}

impl Graph {
    pub fn build(commits: Vec<Commit>) -> Self {
        let index: HashMap<&str, usize> = commits.iter().enumerate().map(|(i, c)| (c.hash.as_str(), i)).collect();
        let branches = Branches::find(&commits, &index);
        // The color of each branch, once it was drawn.
        let mut colors: Vec<Option<u8>> = vec![None; branches.colors.len()];

        let mut lanes: Vec<Option<Lane>> = Vec::new();
        let mut rows = Vec::with_capacity(commits.len());
        for (i, c) in commits.iter().enumerate() {
            let mut color_of = |commit: usize, lanes: &[Option<Lane>]| {
                let branch = branches.of[commit];
                *colors[branch].get_or_insert_with(|| free_color(branches.colors[branch], lanes))
            };
            let color = color_of(i, &lanes);
            let col = lanes
                .iter()
                .position(|lane| lane.is_some_and(|lane| lane.target == i))
                .unwrap_or_else(|| free_slot(&mut lanes));
            lanes[col] = None;

            // Parents that aren't loaded are simply dropped.
            for (n, &p) in c.parents.iter().filter_map(|p| index.get(p.as_str())).enumerate() {
                // The way to a first parent is part of this branch, to any other one of the merged branch.
                let color = if n == 0 { color } else { color_of(p, &lanes) };
                if let Some(lane) = lanes.iter_mut().flatten().find(|lane| lane.target == p) {
                    // Already on its way: an edge leads into that lane, which is the branch's own from here.
                    if branches.of[p] == branches.of[i] {
                        lane.color = color;
                    }
                    continue;
                }
                let slot = if n == 0 { col } else { free_slot(&mut lanes) };
                lanes[slot] = Some(Lane { target: p, color });
            }
            while lanes.last() == Some(&None) {
                lanes.pop();
            }
            rows.push(Row {
                col,
                color,
                after: lanes.clone(),
            });
        }

        let head = commits.iter().position(|commit| {
            commit
                .refs
                .iter()
                .any(|r| matches!(r, CommitRef::Local { head: true, .. } | CommitRef::Head | CommitRef::SvnBase))
        });
        let hash_chars = commits.iter().map(|commit| commit.short_hash.len()).max().unwrap_or(0);
        Graph {
            commits,
            rows,
            more: false,
            head,
            hash_chars,
        }
    }

    /// The lanes above row `r`.
    fn before(&self, r: usize) -> &[Option<Lane>] {
        r.checked_sub(1).map_or(&[], |above| &self.rows[above].after)
    }

    /// Columns needed to draw row `r`.
    fn columns(&self, r: usize) -> usize {
        self.before(r).len().max(self.rows[r].after.len()).max(self.rows[r].col + 1)
    }

    /// Paint the graph cell for row `r` into `rect`, in at most `columns` columns.
    fn paint_row(&self, painter: &egui::Painter, rect: Rect, r: usize, columns: usize) {
        let row = &self.rows[r];
        let before = self.before(r);
        let x = |lane: usize| rect.left() + LANE_WIDTH * (lane.min(columns - 1) as f32 + 0.5);
        let (top, mid, bot) = (rect.top(), rect.center().y, rect.bottom());
        let line = |from: Pos2, to: Pos2, color: u8| painter.line_segment([from, to], Stroke::new(1.6, lane_color(color)));

        // Top half: lanes coming in from the row above.
        for (column, lane) in before.iter().enumerate() {
            let Some(lane) = lane else { continue };
            let end = if lane.target == r { row.col } else { column };
            line(Pos2::new(x(column), top), Pos2::new(x(end), mid), lane.color);
        }
        // Bottom half: lanes continuing to the row below.
        let parents = &self.commits[r].parents;
        for (column, lane) in row.after.iter().enumerate() {
            let Some(lane) = lane else { continue };
            let above = before.get(column).copied().flatten().filter(|above| above.target == lane.target);
            if let Some(above) = above.filter(|_| column != row.col) {
                line(Pos2::new(x(column), mid), Pos2::new(x(column), bot), above.color);
            }
            if let Some(n) = parents.iter().position(|p| *p == self.commits[lane.target].hash) {
                line(
                    Pos2::new(x(row.col), mid),
                    Pos2::new(x(column), bot),
                    if n == 0 { row.color } else { lane.color },
                );
            }
        }

        let c = Pos2::new(x(row.col), mid);
        let color = lane_color(row.color);
        if parents.len() > 1 {
            painter.circle(c, 4.0, painter.ctx().global_style().visuals.panel_fill, Stroke::new(2.0, color));
        } else {
            painter.circle_filled(c, 4.0, color);
        }
    }

    /// Show the whole graph as a virtualised list.
    pub fn ui(&self, ui: &mut egui::Ui, view: &View, mut menu: impl FnMut(&mut egui::Ui, &Commit, Option<&CommitRef>)) -> Output {
        let font = egui::TextStyle::Body.resolve(ui.style());
        let mut mono = egui::TextStyle::Monospace.resolve(ui.style());
        mono.size *= 12.0 / 13.0;
        let row_h = ui.fonts_mut(|f| f.row_height(&font).max(f.row_height(&mono) + 2.0)).max(22.0);
        let columns = Columns::new(ui, &font, &mono, self.hash_chars);
        let mut out = Output::default();
        // Rows above the first commit.
        let extra = usize::from(view.uncommitted.is_some());

        let list = ui.make_persistent_id("commit list");
        let visible_rows = (ui.available_height() / row_h) as usize;
        let moved = self.keyboard(ui, list, view, visible_rows);
        out.selected = moved;
        let reveal = moved.or(view.selected.filter(|_| view.reveal));

        // Rows touch (no item spacing), so the lanes drawn in each row join into
        // continuous lines. show_rows reads the spacing from this ui as well.
        ui.spacing_mut().item_spacing.y = 0.0;
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show_rows(ui, row_h, self.commits.len() + extra, |ui, range| {
                out.near_end = range.end + 200 >= self.commits.len() + extra;
                if let Some(row) = reveal {
                    let row = row + extra;
                    let top = ui.max_rect().top() + (row as f32 - range.start as f32) * row_h;
                    let rect = Rect::from_x_y_ranges(ui.max_rect().x_range(), top..=top + row_h);
                    // One step with a key only scrolls by that; a jump shows what is around.
                    let close = row + 2 >= range.start && row < range.end + 2;
                    let align = (!close).then_some(egui::Align::Center);
                    ui.scroll_to_rect_animation(rect, align, egui::style::ScrollAnimation::none());
                }
                // Only as wide as the rows on the screen need, and never most of a narrow window.
                let most = ((ui.available_width() * 0.35 / LANE_WIDTH) as usize).clamp(1, MAX_COLUMNS);
                let needed = range
                    .clone()
                    .filter_map(|row| row.checked_sub(extra))
                    .map(|r| self.columns(r))
                    .max();
                let lanes = needed.unwrap_or(1).min(most);
                let graph_w = LANE_WIDTH * ui.ctx().animate_value_with_time(list.with("width"), lanes as f32, 0.12) + 6.0;

                for row in range {
                    let (_, rect) = ui.allocate_space(Vec2::new(ui.available_width(), row_h));
                    let text_left = rect.left() + graph_w + 4.0;
                    let Some(r) = row.checked_sub(extra) else {
                        out.open_changes |= self.uncommitted_row(ui, rect, text_left, &font, view.uncommitted.unwrap_or_default());
                        continue;
                    };
                    let c = &self.commits[r];
                    let resp = ui.interact(rect, list.with(&c.hash), Sense::click());
                    let painter = ui.painter_at(rect);
                    let vis = ui.visuals();
                    let is_selected = view.selected == Some(r) || view.compared == Some(r);
                    if is_selected {
                        painter.rect_filled(rect, 0.0, vis.selection.bg_fill);
                    } else if resp.hovered() {
                        painter.rect_filled(rect, 0.0, vis.faint_bg_color);
                    }
                    if view.found.binary_search(&r).is_ok() {
                        let mark = Rect::from_min_max(Pos2::new(text_left - 5.0, rect.top()), Pos2::new(text_left - 2.0, rect.bottom()));
                        painter.rect_filled(mark, 0.0, vis.warn_fg_color);
                    }
                    self.paint_row(&ui.painter_at(rect.with_max_x(text_left - 4.0)), rect, r, most);
                    if extra == 1 && r == 0 && self.head == Some(0) {
                        let x = rect.left() + LANE_WIDTH * 0.5;
                        painter.line_segment(
                            [Pos2::new(x, rect.top()), Pos2::new(x, rect.center().y - 4.0)],
                            Stroke::new(1.6, secondary_text_color(vis)),
                        );
                    }

                    let (text_col, secondary) = if is_selected {
                        let text = vis.selection.stroke.color;
                        // The selection foreground has less contrast to spare on the blue fill.
                        (text, text.gamma_multiply(0.95))
                    } else {
                        (primary_text_color(vis), secondary_text_color(vis))
                    };
                    let right = columns.paint(&painter, rect, c, &font, &mono, secondary);
                    let labels = Rect::from_x_y_ranges(text_left..=right, rect.y_range());
                    // Branch labels take the color of their line in the graph.
                    let lane = lane_color(self.rows[r].color);
                    let (left, badge_clicked) = ref_labels(ui, labels, c, lane, &mono, resp.id, &mut menu);
                    let subject = elided(&painter, &c.subject, font.clone(), text_col, right - left);
                    painter.galley(Pos2::new(left, rect.center().y - subject.size().y / 2.0), subject, text_col);

                    if resp.clicked() || badge_clicked {
                        ui.memory_mut(|memory| memory.request_focus(list));
                        if ui.input(|i| i.modifiers.command) && view.selected.is_some_and(|selected| selected != r) {
                            out.compare = Some(r);
                        } else {
                            out.selected = Some(r);
                        }
                    }
                    resp.context_menu(|ui| menu(ui, c, None));
                }
            });
        out
    }

    /// The row the keyboard moves the selection to. Keys act while the list has the focus, or
    /// nothing has it.
    fn keyboard(&self, ui: &mut egui::Ui, list: egui::Id, view: &View, page: usize) -> Option<usize> {
        ui.interact(ui.available_rect_before_wrap(), list, Sense::focusable_noninteractive());
        let focused = ui.memory(|memory| memory.focused());
        if focused == Some(list) {
            // Without this, egui moves the focus to another widget.
            let filter = egui::EventFilter {
                vertical_arrows: true,
                ..Default::default()
            };
            ui.memory_mut(|memory| memory.set_focus_lock_filter(list, filter));
        } else if focused.is_some() || !view.keyboard {
            return None;
        }
        let last = self.commits.len().checked_sub(1)?;
        let mut row = view.selected;
        ui.input_mut(|input| {
            let mut pressed = |key| input.count_and_consume_key(egui::Modifiers::NONE, key);
            // Nothing selected yet: the first key selects the newest commit.
            let step = |row: Option<usize>, count: usize, by: usize, down: bool| match row {
                _ if count == 0 => row,
                None => Some(0),
                Some(row) if down => Some((row + count * by).min(last)),
                Some(row) => Some(row.saturating_sub(count * by)),
            };
            row = step(row, pressed(egui::Key::ArrowDown), 1, true);
            row = step(row, pressed(egui::Key::ArrowUp), 1, false);
            row = step(row, pressed(egui::Key::PageDown), page.max(2) - 1, true);
            row = step(row, pressed(egui::Key::PageUp), page.max(2) - 1, false);
            if pressed(egui::Key::Home) > 0 {
                row = Some(0);
            }
            if pressed(egui::Key::End) > 0 {
                row = Some(last);
            }
        });
        row.filter(|_| row != view.selected)
    }

    /// The row for changes that aren't committed. True when clicked.
    fn uncommitted_row(&self, ui: &mut egui::Ui, rect: Rect, text_left: f32, font: &egui::FontId, text: &str) -> bool {
        let resp = ui
            .interact(rect, ui.scope_id().with("uncommitted"), Sense::click())
            .on_hover_text("Show in Source Control");
        let painter = ui.painter_at(rect);
        let vis = ui.visuals();
        if resp.hovered() {
            painter.rect_filled(rect, 0.0, vis.faint_bg_color);
        }
        let color = secondary_text_color(vis);
        let center = Pos2::new(rect.left() + LANE_WIDTH * 0.5, rect.center().y);
        painter.circle_stroke(center, 4.0, Stroke::new(1.6, color));
        if self.head == Some(0) {
            painter.line_segment(
                [center + Vec2::new(0.0, 4.8), Pos2::new(center.x, rect.bottom())],
                Stroke::new(1.6, color),
            );
        }
        let galley = elided(
            &painter,
            text,
            font.clone(),
            primary_text_color(vis),
            rect.right() - text_left - 8.0,
        );
        painter.galley(Pos2::new(text_left, center.y - galley.size().y / 2.0), galley, Color32::WHITE);
        resp.clicked()
    }
}

/// One line of text that ends in "…" when it is wider than `width`.
fn elided(painter: &egui::Painter, text: &str, font: egui::FontId, color: Color32, width: f32) -> Arc<egui::Galley> {
    let mut job = egui::text::LayoutJob::simple_singleline(text.into(), font, color);
    job.wrap = egui::text::TextWrapping::truncate_at_width(width.max(0.0));
    painter.layout_job(job)
}

/// The columns right of the subject, which are always on the screen: the window's width decides
/// which of them there is room for.
struct Columns {
    hash: f32,
    date: f32,
    author: f32,
}

impl Columns {
    const GAP: f32 = 14.0;

    fn new(ui: &egui::Ui, font: &egui::FontId, mono: &egui::FontId, hash_chars: usize) -> Self {
        let width = ui.available_width();
        let measure = |text: String, font: &egui::FontId| ui.painter().layout_no_wrap(text, font.clone(), Color32::WHITE).size().x;
        Self {
            hash: measure("0".repeat(hash_chars), mono),
            date: if width < 420.0 {
                0.0
            } else {
                measure("0000-00-00 00:00".into(), font)
            },
            author: if width < 720.0 { 0.0 } else { (width * 0.14).min(170.0) },
        }
    }

    /// Paints them and returns where the space for the subject ends.
    fn paint(&self, painter: &egui::Painter, rect: Rect, c: &Commit, font: &egui::FontId, mono: &egui::FontId, color: Color32) -> f32 {
        let cy = rect.center().y;
        let mut right = rect.right() - 8.0;
        for (width, text, font) in [
            (self.hash, &c.short_hash, mono),
            (self.date, &c.date, font),
            (self.author, &c.author, font),
        ] {
            if width > 0.0 {
                let galley = elided(painter, text, font.clone(), color, width);
                let left = right - width;
                painter.galley(Pos2::new(left, cy - galley.size().y / 2.0), galley, color);
                right = left - Self::GAP;
            }
        }
        right
    }
}

/// The branch and tag labels of a commit, in at most half of `area`: the subject has to stay
/// readable, so the rest are counted. Returns where they end and whether one was clicked.
fn ref_labels(
    ui: &egui::Ui,
    area: Rect,
    c: &Commit,
    lane: Color32,
    mono: &egui::FontId,
    id: egui::Id,
    menu: &mut impl FnMut(&mut egui::Ui, &Commit, Option<&CommitRef>),
) -> (f32, bool) {
    let painter = ui.painter_at(area);
    let (mut x, limit) = (area.left(), area.left() + area.width() * 0.5);
    let mut clicked = false;
    let mut label = |x: &mut f32, galley: Arc<egui::Galley>, color: Color32, i: usize| {
        let min = Pos2::new(*x, area.center().y - galley.size().y / 2.0 - 1.0);
        let bg = Rect::from_min_size(min, galley.size() + Vec2::new(8.0, 2.0));
        painter.rect_filled(bg, 3.0, color);
        painter.galley(bg.min + Vec2::new(4.0, 1.0), galley, label_text(color));
        *x = bg.right() + 4.0;
        let response = ui.interact(bg, id.with(i), Sense::click());
        clicked |= response.clicked();
        response
    };
    let refs: Vec<_> = c.labels().collect();
    for (i, &reference) in refs.iter().enumerate() {
        let (text, color) = ref_style(c, reference, lane);
        let more = refs.len() - i;
        // Room for the "+3" that may have to follow.
        let room = limit - x - 8.0 - if more > 1 { 36.0 } else { 0.0 };
        let galley = elided(&painter, &text, mono.clone(), label_text(color), room.max(48.0));
        if i > 0 && galley.elided {
            let names: Vec<_> = refs[i..].iter().map(|r| ref_style(c, r, lane).0).collect();
            let galley = elided(&painter, &format!("+{more}"), mono.clone(), label_text(lane), f32::INFINITY);
            label(&mut x, galley, lane, i).on_hover_text(names.join("\n"));
            break;
        }
        let cut = galley.elided;
        let mut badge = label(&mut x, galley, color, i);
        let hover = match reference {
            CommitRef::Local { name, .. } if c.is_synced(reference) => format!("{name}, the same on origin"),
            CommitRef::Remote(name) => name.clone(),
            _ if cut => text,
            _ => String::new(),
        };
        if !hover.is_empty() {
            badge = badge.on_hover_text(hover);
        }
        if matches!(reference, CommitRef::Local { .. } | CommitRef::Remote(_) | CommitRef::Tag(_)) {
            badge.context_menu(|ui| menu(ui, c, Some(reference)));
        } else {
            if matches!(reference, CommitRef::SvnBase) {
                badge = badge.on_hover_text(format!("Working copy is at {}", c.short_hash));
            }
            badge.context_menu(|ui| menu(ui, c, None));
        }
    }
    (x, clicked)
}

fn free_slot(lanes: &mut Vec<Option<Lane>>) -> usize {
    lanes.iter().position(Option::is_none).unwrap_or_else(|| {
        lanes.push(None);
        lanes.len() - 1
    })
}

/// `wanted`, or the next color that no lane uses here, if there is one. The main branch's color is
/// left to it unless all others are taken.
fn free_color(wanted: u8, lanes: &[Option<Lane>]) -> u8 {
    if wanted == MAIN_COLOR {
        return wanted;
    }
    let count = PALETTE.len() as u8;
    (0..count)
        .map(|step| (wanted + step) % count)
        .filter(|&color| color != MAIN_COLOR)
        .find(|&color| !lanes.iter().flatten().any(|lane| lane.color == color))
        .unwrap_or(wanted)
}

/// Label text and fill: branches (and HEAD) in their lane's color; remote branches a
/// little darker so local and remote copies of a branch can be told apart; tags amber.
/// A cloud marks what is on a remote.
fn ref_style(c: &Commit, r: &CommitRef, lane: Color32) -> (String, Color32) {
    let darker = |c: Color32| Color32::from_rgb((c.r() as f32 * 0.7) as u8, (c.g() as f32 * 0.7) as u8, (c.b() as f32 * 0.7) as u8);
    match r {
        CommitRef::Local { name, head } => {
            let dot = if *head { "● " } else { "" };
            let cloud = if c.is_synced(r) { format!(" {}", ic::CLOUD) } else { String::new() };
            (format!("{dot}{name}{cloud}"), lane)
        }
        CommitRef::Remote(name) => (format!("{} {}", ic::CLOUD, r.on_origin().unwrap_or(name)), darker(lane)),
        CommitRef::Other(name) => (name.clone(), darker(lane)),
        CommitRef::Tag(name) => (name.clone(), Color32::from_rgb(0x9a, 0x6d, 0x14)),
        CommitRef::Head => ("HEAD".into(), lane),
        CommitRef::SvnBase => ("●".into(), lane),
    }
}

/// Black or white, whichever reads better on `fill`.
fn label_text(fill: Color32) -> Color32 {
    let luminance = 0.299 * f32::from(fill.r()) + 0.587 * f32::from(fill.g()) + 0.114 * f32::from(fill.b());
    if luminance > 150.0 {
        Color32::from_rgb(0x1e, 0x1e, 0x1e)
    } else {
        Color32::WHITE
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, Key, Modifiers, PointerButton};

    fn commit(hash: &str, parents: &str, branches: &[&str]) -> Commit {
        Commit {
            hash: hash.into(),
            short_hash: hash.into(),
            parents: parents.split_whitespace().map(str::to_owned).collect(),
            author: "Somebody With A Long Name".into(),
            date: "2026-12-16 10:00".into(),
            refs: branches
                .iter()
                .map(|name| CommitRef::Local {
                    name: (*name).into(),
                    head: false,
                })
                .collect(),
            subject: format!("subject of {hash}"),
            message: String::new(),
        }
    }

    /// One frame of the list, with the texts drawn and where.
    fn frame(ctx: &egui::Context, graph: &Graph, view: &View, width: f32, events: Vec<Event>) -> (Output, Vec<(String, Rect)>) {
        let mut out = Output::default();
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(width, 220.0))),
            events,
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| out = graph.ui(ui, view, |_, _, _| {}));
        output.textures_delta.clear();
        let texts = output.shapes.iter().filter_map(|shape| match &shape.shape {
            egui::Shape::Text(text) => {
                let drawn = text.galley.rows.iter().map(|row| row.text()).collect();
                Some((drawn, text.visual_bounding_rect()))
            }
            _ => None,
        });
        (out, texts.collect())
    }

    fn key(key: Key) -> Vec<Event> {
        vec![Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }]
    }

    fn click(pos: Pos2, modifiers: Modifiers) -> Vec<Event> {
        let button = |pressed| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers,
        };
        vec![
            Event::ModifiersChanged(modifiers),
            Event::PointerMoved(pos),
            button(true),
            button(false),
        ]
    }

    #[test]
    fn a_branch_keeps_its_color_in_any_column() {
        // topic is newer, so main's commits below the fork are reached from it first.
        let commits = || {
            vec![
                commit("t2", "t1", &["topic"]),
                commit("m3", "m2 t1", &["main"]),
                commit("t1", "m1", &[]),
                commit("m2", "m1", &[]),
                commit("m1", "m0", &[]),
                commit("m0", "", &[]),
            ]
        };
        let graph = Graph::build(commits());
        let colors: Vec<u8> = graph.rows.iter().map(|row| row.color).collect();
        let topic = colors[0];
        assert_ne!(topic, MAIN_COLOR);
        assert_eq!(colors, [topic, MAIN_COLOR, topic, MAIN_COLOR, MAIN_COLOR, MAIN_COLOR]);

        // A newer commit of another branch moves the columns, not the colors.
        let mut newer = commits();
        newer.insert(0, commit("x1", "m0", &["other"]));
        let moved = Graph::build(newer);
        assert_ne!(moved.rows[1].col, graph.rows[0].col);
        assert_eq!(moved.rows[2].color, MAIN_COLOR);
        assert_ne!(moved.rows[0].color, moved.rows[1].color);

        // Commits only origin has are on the same branch, also with other branches beside it.
        let mut ahead = commits();
        ahead[0].refs = vec![CommitRef::Remote("origin/topic".into())];
        ahead[2].refs = vec![CommitRef::Local {
            name: "topic".into(),
            head: false,
        }];
        let ahead = Graph::build(ahead);
        assert_eq!(ahead.rows[0].color, ahead.rows[2].color);
        assert_eq!(ahead.rows[0].color, topic);

        // The remote says which branch is the main one.
        let mut named = commits();
        named[0].refs.push(CommitRef::Remote("origin/topic".into()));
        named[0].refs.push(CommitRef::Other("origin/HEAD".into()));
        let colors: Vec<_> = Graph::build(named).rows.iter().map(|row| row.color == MAIN_COLOR).collect();
        assert_eq!(colors, [true, false, true, false, true, true]);
    }

    #[test]
    fn date_and_hash_stay_on_the_screen_and_the_graph_is_as_wide_as_its_rows() {
        let mut commits: Vec<Commit> = (0..40)
            .map(|i| commit(&format!("c{i:03}"), &format!("c{:03}", i + 1), &[]))
            .collect();
        // Far below the visible rows: many branches at once.
        commits.extend((0..20).map(|i| commit(&format!("b{i:03}"), "zzz", &[])));
        commits.push(commit("zzz", "", &[]));
        commits[2].refs = (0..9).map(|i| CommitRef::Tag(format!("release-number-{i}"))).collect();
        let graph = Graph::build(commits);
        for width in [360.0, 700.0, 1400.0] {
            let ctx = egui::Context::default();
            let view = View::default();
            let (_, texts) = frame(&ctx, &graph, &view, width, vec![]);
            assert!(texts.iter().all(|(_, rect)| rect.right() <= width), "{width}: {texts:?}");
            assert!(texts.iter().any(|(text, _)| text == "c000"), "{width}");
            assert_eq!(texts.iter().any(|(text, _)| text == "2026-12-16 10:00"), width > 420.0);
            let subject = texts.iter().find(|(text, _)| text.starts_with("subj")).unwrap();
            assert!(subject.1.left() < 40.0, "{width}: {subject:?}");
            // Nine labels leave room for the subject.
            let labels = texts.iter().filter(|(text, _)| text.starts_with("release")).count();
            assert!((1..9).contains(&labels));
            assert!(
                texts.iter().any(|(text, _)| *text == format!("+{}", 9 - labels)),
                "{width}: {texts:?}"
            );
        }
    }

    #[test]
    fn keys_and_clicks_select_and_compare() {
        let commits = (0..100)
            .map(|i| commit(&format!("c{i:03}"), &format!("c{:03}", i + 1), &[]))
            .collect();
        let graph = Graph::build(commits);
        let ctx = egui::Context::default();
        let mut view = View {
            keyboard: true,
            uncommitted: Some("2 uncommitted changes"),
            ..Default::default()
        };
        frame(&ctx, &graph, &view, 900.0, vec![]);
        for (pressed, expected) in [
            (Key::ArrowDown, 0),
            (Key::ArrowDown, 1),
            (Key::End, 99),
            (Key::ArrowUp, 98),
            (Key::PageUp, 89),
            (Key::Home, 0),
        ] {
            let (out, _) = frame(&ctx, &graph, &view, 900.0, key(pressed));
            assert_eq!(out.selected, Some(expected), "{pressed:?}");
            view.selected = out.selected;
            // The selected commit was scrolled into view.
            frame(&ctx, &graph, &view, 900.0, vec![]);
            let (_, texts) = frame(&ctx, &graph, &view, 900.0, vec![]);
            let hash = &graph.commits[expected].hash;
            let (_, rect) = texts
                .iter()
                .find(|(text, _)| text == hash)
                .unwrap_or_else(|| panic!("{pressed:?}: {texts:?}"));
            assert!(rect.top() >= 0.0 && rect.bottom() <= 220.0, "{pressed:?}: {rect:?}");
        }
        // Something else has the keyboard.
        view.keyboard = false;
        assert_eq!(frame(&ctx, &graph, &view, 900.0, key(Key::ArrowDown)).0.selected, None);

        let (_, texts) = frame(&ctx, &graph, &view, 900.0, vec![]);
        let at = |text: &str| texts.iter().find(|(t, _)| t == text).unwrap().1.center();
        let click = |text: &str, modifiers| frame(&ctx, &graph, &view, 900.0, click(at(text), modifiers)).0;
        assert!(click("2 uncommitted changes", Modifiers::NONE).open_changes);
        assert_eq!(click("c003", Modifiers::COMMAND).compare, Some(3));
        let out = click("c002", Modifiers::NONE);
        assert_eq!((out.selected, out.compare), (Some(2), None));
        // The list has the focus now.
        assert_eq!(frame(&ctx, &graph, &view, 900.0, key(Key::ArrowDown)).0.selected, Some(1));
    }
}
