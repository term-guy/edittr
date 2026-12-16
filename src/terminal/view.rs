//! Draws a terminal's screen and turns keys and the mouse into input for its program.

use super::links::{self, Link};
use super::{Terminal, keys};
use crate::theme::{Palette, Part};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{TermMode, viewport_to_point};
use alacritty_terminal::vte::ansi::{Color, CursorShape, NamedColor};
use eframe::egui::{self, Color32, Event, FontId, Key, Modifiers, PointerButton, Pos2, Rect, Sense, Stroke, Vec2};
use std::path::Path;

/// Selection, scrolling and IME state of one terminal's view.
#[derive(Default)]
pub(super) struct State {
    selecting: bool,
    /// Wheel movement that doesn't add up to a whole line yet.
    scroll: f32,
    preedit: String,
    /// Cell of the last reported mouse movement.
    reported: Option<(usize, usize)>,
    /// The button went down on a link: the program isn't told about the click.
    link_pressed: bool,
}

pub(crate) struct Colors {
    background: Color32,
    foreground: Color32,
    selection: Color32,
    ansi: [Color32; 16],
}

impl Colors {
    pub(crate) fn new(palette: &Palette, dark: bool) -> Self {
        const DARK: [u32; 16] = [
            0x3b3f46, 0xe06c75, 0x8fc379, 0xdfb865, 0x61a8ee, 0xc678dd, 0x56b6c2, 0xc8ccd4, 0x6b7280, 0xf28b93, 0xa9d994, 0xf0d08a,
            0x86c1fb, 0xdb9bee, 0x7fd0da, 0xf4f5f7,
        ];
        const LIGHT: [u32; 16] = [
            0x24292f, 0xc0262d, 0x1a7f37, 0x8a5a00, 0x0a58c2, 0x8a3fa0, 0x0b7285, 0x6e7781, 0x57606a, 0xa40e26, 0x2c974b, 0x6f4700,
            0x2f7de1, 0xa475f9, 0x1b8fa3, 0x8c959f,
        ];
        let rgb = |n: u32| Color32::from_rgb((n >> 16) as u8, (n >> 8) as u8, n as u8);
        let foreground = if palette.uses_legacy_color(Part::Foreground) {
            // That gray is meant for text between syntax colors; a terminal is mostly plain text.
            Color32::from_gray(if dark { 208 } else { 40 })
        } else {
            palette.color(Part::Foreground)
        };
        Self {
            background: palette.color(Part::Background),
            foreground,
            selection: palette.color(Part::Selection),
            ansi: (if dark { DARK } else { LIGHT }).map(rgb),
        }
    }

    /// A color by its xterm number (from 256: foreground, background, cursor).
    pub(super) fn index(&self, i: usize) -> Color32 {
        match i {
            0..16 => self.ansi[i],
            16..232 => {
                let level = |n: usize| if n == 0 { 0 } else { (n * 40 + 55) as u8 };
                let i = i - 16;
                Color32::from_rgb(level(i / 36), level(i / 6 % 6), level(i % 6))
            }
            232..=255 => Color32::from_gray(((i - 232) * 10 + 8) as u8),
            // 256 is the foreground.
            257 => self.background,
            _ => self.foreground,
        }
    }

    fn resolve(&self, color: Color, flags: Flags) -> Color32 {
        match color {
            Color::Spec(c) => Color32::from_rgb(c.r, c.g, c.b),
            // Bold has no font of its own here: the bright variant sets it apart, as in xterm.
            Color::Indexed(i) if i < 8 && flags.contains(Flags::BOLD) => self.ansi[usize::from(i) + 8],
            Color::Indexed(i) => self.index(usize::from(i)),
            Color::Named(name) => match name as usize {
                i @ 0..8 if flags.contains(Flags::BOLD) => self.ansi[i + 8],
                i if (NamedColor::DimBlack as usize..=NamedColor::DimWhite as usize).contains(&i) => {
                    self.ansi[i - NamedColor::DimBlack as usize].gamma_multiply(0.7)
                }
                i => self.index(i),
            },
        }
    }
}

#[derive(Clone, PartialEq)]
struct Style {
    fg: Color32,
    bg: Option<Color32>,
    italic: bool,
    underline: bool,
    strikeout: bool,
}

/// Neighboring cells drawn as one piece of text.
struct Run {
    row: usize,
    col: usize,
    cells: usize,
    text: String,
    style: Style,
}

/// What a frame needs from the screen, copied so the PTY thread isn't held up by drawing.
struct Screen {
    runs: Vec<Run>,
    cursor: Option<(usize, usize, CursorShape, usize)>,
    offset: usize,
    history: usize,
}

#[derive(Default)]
pub(crate) struct Output {
    pub focused: bool,
    /// A link was clicked with Ctrl/Cmd held.
    pub open: Option<Link>,
}

fn screen(term: &Terminal, colors: &Colors) -> Screen {
    let term = term.term.lock();
    let content = term.renderable_content();
    let offset = content.display_offset;
    let mut runs: Vec<Run> = Vec::new();
    for cell in content.display_iter {
        let flags = cell.flags;
        if flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
            continue;
        }
        let (row, col) = ((cell.point.line.0 + offset as i32) as usize, cell.point.column.0);
        let mut fg = colors.resolve(cell.fg, flags);
        let mut bg = (cell.bg != Color::Named(NamedColor::Background)).then(|| colors.resolve(cell.bg, Flags::empty()));
        if flags.contains(Flags::DIM) {
            fg = fg.gamma_multiply(0.7);
        }
        if flags.contains(Flags::INVERSE) {
            let back = bg.unwrap_or(colors.background);
            bg = Some(fg);
            fg = back;
        }
        if content.selection.is_some_and(|s| s.contains(cell.point)) {
            bg = Some(colors.selection);
        }
        let c = if flags.contains(Flags::HIDDEN) || cell.c == '\t' {
            ' '
        } else {
            cell.c
        };
        let style = Style {
            fg,
            bg,
            italic: flags.contains(Flags::ITALIC),
            underline: flags.intersects(Flags::ALL_UNDERLINES),
            strikeout: flags.contains(Flags::STRIKEOUT),
        };
        let blank = c == ' ' && bg.is_none() && !style.underline && !style.strikeout;
        // Other characters may come from a fallback font with another width: each gets its own
        // place, so the columns stay aligned.
        let wide = if flags.contains(Flags::WIDE_CHAR) { 2 } else { 1 };
        if let Some(run) = runs.last_mut()
            && c.is_ascii()
            && run.row == row
            && run.col + run.cells == col
            && run.text.is_ascii()
            && (run.style == style || blank && run.style.bg.is_none() && !run.style.underline && !run.style.strikeout)
        {
            run.text.push(c);
            run.cells += 1;
            continue;
        }
        if blank {
            continue;
        }
        let mut text = String::from(c);
        text.extend(cell.zerowidth().into_iter().flatten());
        runs.push(Run {
            row,
            col,
            cells: wide,
            text,
            style,
        });
    }
    let cursor = content.cursor;
    let row = cursor.point.line.0 + offset as i32;
    let visible = cursor.shape != CursorShape::Hidden && (0..term.screen_lines() as i32).contains(&row);
    let wide = term.grid()[cursor.point].flags.contains(Flags::WIDE_CHAR);
    Screen {
        runs,
        cursor: visible.then_some((row as usize, cursor.point.column.0, cursor.shape, if wide { 2 } else { 1 })),
        offset,
        history: term.history_size(),
    }
}

/// The text of the wrapped line through viewport cell (`col`, `row`), and that cell's byte in it.
fn line_at(term: &Terminal, col: usize, row: usize) -> (String, usize, Vec<(usize, usize)>) {
    let term = term.term.lock();
    let grid = term.grid();
    let offset = grid.display_offset() as i32;
    let last = term.last_column();
    let wraps = |line: Line| grid[line][last].flags.contains(Flags::WRAPLINE);
    let here = Line(row as i32 - offset);
    let (mut first, mut end) = (here, here);
    // A few rows are plenty for a path.
    while first > term.topmost_line() && here.0 - first.0 < 8 && wraps(first - 1) {
        first -= 1;
    }
    while end < term.bottommost_line() && end.0 - here.0 < 8 && wraps(end) {
        end += 1;
    }
    let (mut text, mut at, mut cells) = (String::new(), 0, Vec::new());
    for line in first.0..=end.0 {
        for column in 0..=last.0 {
            let cell = &grid[Line(line)][Column(column)];
            if line == here.0 && column == col {
                at = text.len();
            }
            if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                continue;
            }
            // The cell every byte is drawn in, to underline a link.
            cells.extend(std::iter::repeat_n(((line + offset) as usize, column), cell.c.len_utf8()));
            text.push(cell.c);
        }
    }
    (text, at, cells)
}

/// The link at a cell of the screen, and the cells it covers: one the program marked as such
/// (OSC 8), else what looks like one in the text.
fn link_at(term: &Terminal, col: usize, row: usize, rows: usize) -> Option<(Vec<(usize, usize)>, Link)> {
    let (text, at, cells) = line_at(term, col, row);
    let in_text = links::at(&text, at);
    {
        let term = term.term.lock();
        let grid = term.grid();
        let offset = grid.display_offset() as i32;
        let target = |row: usize, col: usize| grid[Line(row as i32 - offset)][Column(col)].hyperlink();
        if row < grid.screen_lines()
            && col < grid.columns()
            && let Some(marked) = target(row, col)
            && let Some(mut link) = links::from_uri(marked.uri())
        {
            // The text may say the line when the address doesn't.
            if let (
                Link::File { path, line: line @ 0, col },
                Some((
                    _,
                    Link::File {
                        path: shown,
                        line: l,
                        col: c,
                    },
                )),
            ) = (&mut link, &in_text)
                && Path::new(path).file_name() == Path::new(shown).file_name()
            {
                (*line, *col) = (*l, *c);
            }
            let covered = (0..rows.min(grid.screen_lines()))
                .flat_map(|row| (0..grid.columns()).map(move |col| (row, col)))
                .filter(|&(row, col)| target(row, col).as_ref() == Some(&marked))
                .collect();
            return Some((covered, link));
        }
    }
    let (range, link) = in_text?;
    let mut covered: Vec<_> = cells[range].iter().copied().filter(|(row, _)| *row < rows).collect();
    covered.dedup();
    Some((covered, link))
}

pub(crate) fn show(ui: &mut egui::Ui, term: &mut Terminal, id: egui::Id, colors: &Colors, take_focus: bool) -> Output {
    let font = egui::TextStyle::Name(crate::fonts::EDITOR_FAMILY.into()).resolve(ui.style());
    let (cell_w, row_h) = ui.fonts_mut(|f| {
        let sample = f.layout_no_wrap("0".repeat(40), font.clone(), Color32::WHITE);
        (sample.size().x / 40.0, f.row_height(&font))
    });
    let rect = ui.available_rect_before_wrap();
    let pad = 6.0;
    let cols = ((rect.width() - 2.0 * pad) / cell_w).floor().clamp(2.0, 1000.0) as usize;
    let rows = (rect.height() / row_h).floor().clamp(1.0, 500.0) as usize;
    term.resize((cols, rows));
    let response = ui.interact(rect, id, Sense::click_and_drag());
    ui.advance_cursor_after_rect(rect);
    if take_focus || response.is_pointer_button_down_on() {
        ui.memory_mut(|m| m.request_focus(id));
    }
    let mut out = Output {
        focused: ui.memory(|m| m.has_focus(id)),
        open: None,
    };
    let origin = rect.min + Vec2::new(pad, 0.0);
    let mac = ui.ctx().os() == egui::os::OperatingSystem::Mac;

    if out.focused {
        ui.memory_mut(|m| {
            m.set_focus_lock_filter(
                id,
                egui::EventFilter {
                    tab: true,
                    horizontal_arrows: true,
                    vertical_arrows: true,
                    escape: true,
                },
            )
        });
        keyboard(ui, term, mac, rows);
    }
    let hovered = pointer(ui, term, &response, &mut out, origin, (cell_w, row_h), (cols, rows));

    let screen = screen(term, colors);
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 0.0, colors.background);
    let cell = |row: usize, col: usize| origin + Vec2::new(col as f32 * cell_w, row as f32 * row_h);
    for run in &screen.runs {
        if let Some(bg) = run.style.bg {
            // Whole pixels, or thin lines show between neighbors.
            let area = Rect::from_min_max(cell(run.row, run.col), cell(run.row + 1, run.col + run.cells));
            painter.rect_filled(whole_pixels(&painter, area), 0.0, bg);
        }
    }
    let block = match screen.cursor {
        Some((row, col, CursorShape::Block, wide)) if out.focused && term.running() => {
            painter.rect_filled(
                Rect::from_min_max(cell(row, col), cell(row + 1, col + wide)),
                0.0,
                colors.foreground,
            );
            Some((row, col))
        }
        _ => None,
    };
    for run in &screen.runs {
        draw_text(&painter, cell(run.row, run.col), run, &font, (cell_w, row_h), run.style.fg);
        if let Some((row, col)) = block
            && row == run.row
            && (run.col..run.col + run.cells).contains(&col)
            && let Some(c) = run.text.chars().nth(if run.text.is_ascii() { col - run.col } else { 0 })
        {
            painter.text(cell(row, col), egui::Align2::LEFT_TOP, c, font.clone(), colors.background);
        }
    }
    if let Some((row, col, shape, wide)) = screen.cursor
        && term.running()
        && block.is_none()
    {
        let area = Rect::from_min_max(cell(row, col), cell(row + 1, col + wide));
        let stroke = Stroke::new(1.0, colors.foreground);
        match shape {
            _ if !out.focused => {
                painter.rect_stroke(area, 0.0, stroke, egui::StrokeKind::Inside);
            }
            CursorShape::Underline => {
                painter.rect_filled(
                    Rect::from_min_max(area.left_bottom() - Vec2::new(0.0, 2.0), area.max),
                    0.0,
                    colors.foreground,
                );
            }
            _ => {
                painter.rect_filled(Rect::from_min_size(area.min, Vec2::new(2.0, row_h)), 0.0, colors.foreground);
            }
        }
    }
    if let Some(cells) = hovered {
        for (row, col) in cells {
            painter.line_segment(
                [
                    cell(row + 1, col) - Vec2::new(0.0, 1.0),
                    cell(row + 1, col + 1) - Vec2::new(0.0, 1.0),
                ],
                Stroke::new(1.0, colors.foreground),
            );
        }
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    } else if response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::Text);
    }
    if screen.history > 0 && (screen.offset > 0 || response.hovered()) {
        // Where the view is in the scrollback.
        let total = (screen.history + rows) as f32;
        let height = (rows as f32 / total * rect.height()).max(16.0);
        let y = (screen.history - screen.offset) as f32 / screen.history as f32 * (rect.height() - height);
        let bar = Rect::from_min_size(rect.right_top() + Vec2::new(-4.0, y), Vec2::new(3.0, height));
        painter.rect_filled(bar, 1.5, colors.foreground.gamma_multiply(0.35));
    }
    if out.focused
        && let Some((row, col, ..)) = screen.cursor
    {
        let at = Rect::from_min_size(cell(row, col), Vec2::new(cell_w, row_h));
        let preedit = &term.view.preedit;
        if !preedit.is_empty() {
            let galley = painter.layout_no_wrap(preedit.clone(), font, colors.foreground);
            let area = Rect::from_min_size(at.min, galley.size());
            painter.rect_filled(area, 0.0, colors.background);
            painter.galley(at.min, galley, colors.foreground);
            painter.line_segment([area.left_bottom(), area.right_bottom()], Stroke::new(1.0, colors.foreground));
        }
        ui.output_mut(|o| {
            o.ime = Some(egui::output::IMEOutput {
                rect,
                cursor_rect: at,
                purpose: egui::IMEPurpose::Terminal,
                should_interrupt_composition: false,
            })
        });
    }
    out
}

fn whole_pixels(painter: &egui::Painter, area: Rect) -> Rect {
    let scale = painter.ctx().pixels_per_point();
    let round = |v: f32| (v * scale).round() / scale;
    Rect::from_min_max(
        Pos2::new(round(area.min.x), round(area.min.y)),
        Pos2::new(round(area.max.x), round(area.max.y)),
    )
}

fn draw_text(painter: &egui::Painter, at: Pos2, run: &Run, font: &FontId, (cell_w, row_h): (f32, f32), color: Color32) {
    // Block characters as rectangles: the font's own leave gaps between rows.
    let width = run.cells as f32 * cell_w;
    let part = match run.text.as_str() {
        "█" => Some((0.0, 0.0, 1.0, 1.0)),
        "▀" => Some((0.0, 0.0, 1.0, 0.5)),
        "▄" => Some((0.0, 0.5, 1.0, 1.0)),
        "▌" => Some((0.0, 0.0, 0.5, 1.0)),
        "▐" => Some((0.5, 0.0, 1.0, 1.0)),
        _ => None,
    };
    if let Some((x0, y0, x1, y1)) = part {
        let area = Rect::from_min_max(at + Vec2::new(x0 * width, y0 * row_h), at + Vec2::new(x1 * width, y1 * row_h));
        painter.rect_filled(whole_pixels(painter, area), 0.0, color);
        return;
    }
    let line = |on: bool| if on { Stroke::new(1.0, color) } else { Stroke::NONE };
    let format = egui::TextFormat {
        font_id: font.clone(),
        color,
        italics: run.style.italic,
        underline: line(run.style.underline),
        strikethrough: line(run.style.strikeout),
        ..Default::default()
    };
    let mut job = egui::text::LayoutJob::single_section(run.text.clone(), format);
    job.wrap.max_width = f32::INFINITY;
    let galley = painter.layout_job(job);
    painter.galley(at, galley, color);
}

fn keyboard(ui: &egui::Ui, term: &mut Terminal, mac: bool, rows: usize) {
    let mode = term.mode();
    let app_cursor = mode.contains(TermMode::APP_CURSOR);
    let (events, mods) = ui.input(|i| (i.events.clone(), i.modifiers));
    for event in events {
        match event {
            // Alt+letter is Escape and the letter, except on a Mac, where Option types symbols
            // (and AltGr elsewhere, which arrives as Ctrl+Alt).
            Event::Text(text) if !mac && mods.alt && !mods.ctrl => term.input(format!("\x1b{text}")),
            Event::Text(text) => term.input(text),
            Event::Paste(text) => term.paste(&text),
            Event::Ime(egui::ImeEvent::Preedit { text, .. }) => term.view.preedit = text,
            Event::Ime(egui::ImeEvent::Commit(text)) => {
                term.view.preedit.clear();
                term.input(text);
            }
            // Ctrl+C on Windows and Linux: copies a selection, else interrupts.
            Event::Copy => {
                if !copy(ui.ctx(), term) && !mac {
                    term.input("\x03");
                }
            }
            Event::Cut if mac => {}
            Event::Cut => term.input("\x18"),
            Event::Key {
                key,
                pressed: true,
                modifiers: m,
                ..
            } => {
                if !mac && m.ctrl && m.shift && key == Key::C {
                    copy(ui.ctx(), term);
                } else if !mac && m.ctrl && m.shift && key == Key::V {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::RequestPaste);
                } else if mac && m.command && key == Key::A {
                    select_all(term);
                } else if mac && m.command && key == Key::K {
                    term.clear();
                } else if m.shift && !mode.contains(TermMode::ALT_SCREEN) && scroll_key(term, key, rows) {
                } else if let Some(bytes) = keys::encode(key, m, app_cursor, mac) {
                    term.input(bytes);
                }
            }
            _ => {}
        }
    }
}

fn scroll_key(term: &Terminal, key: Key, rows: usize) -> bool {
    let scroll = match key {
        Key::PageUp => Scroll::Delta(rows as i32 - 1),
        Key::PageDown => Scroll::Delta(1 - rows as i32),
        Key::Home => Scroll::Top,
        Key::End => Scroll::Bottom,
        _ => return false,
    };
    term.term.lock().scroll_display(scroll);
    true
}

fn copy(ctx: &egui::Context, term: &Terminal) -> bool {
    let text = term.term.lock().selection_to_string().filter(|text| !text.is_empty());
    let copied = text.is_some();
    if let Some(text) = text {
        ctx.copy_text(text);
    }
    copied
}

fn select_all(term: &Terminal) {
    let mut term = term.term.lock();
    let mut selection = Selection::new(SelectionType::Simple, Point::new(term.topmost_line(), Column(0)), Side::Left);
    selection.update(Point::new(term.bottommost_line(), term.last_column()), Side::Right);
    term.selection = Some(selection);
}

/// Mouse: reports to programs that ask for them (Shift keeps it here), else selection, scrolling
/// and links. Returns the cells of the link under the pointer while Ctrl/Cmd is held.
#[allow(clippy::too_many_arguments)]
fn pointer(
    ui: &egui::Ui,
    term: &mut Terminal,
    response: &egui::Response,
    out: &mut Output,
    origin: Pos2,
    (cell_w, row_h): (f32, f32),
    (cols, rows): (usize, usize),
) -> Option<Vec<(usize, usize)>> {
    let mode = term.mode();
    let mods = ui.input(|i| i.modifiers);
    let reports = mode.intersects(TermMode::MOUSE_MODE) && !mods.shift;
    let cell_at = |p: Pos2| {
        let at = p - origin;
        let col = ((at.x / cell_w).max(0.0) as usize).min(cols - 1);
        let row = ((at.y / row_h).max(0.0) as usize).min(rows - 1);
        (col, row, at.x / cell_w - col as f32 > 0.5)
    };
    let sgr = mode.contains(TermMode::SGR_MOUSE);

    if response.hovered() {
        term.view.scroll += ui.input(|i| i.smooth_scroll_delta.y) / row_h;
        let lines = term.view.scroll.trunc();
        term.view.scroll -= lines;
        let count = lines.abs() as usize;
        if count > 0 {
            let up = lines > 0.0;
            if reports {
                if let Some(p) = response.hover_pos() {
                    let (col, row, _) = cell_at(p);
                    if let Some(report) = keys::mouse(if up { 64 } else { 65 }, col, row, true, mods, sgr) {
                        term.write(report.repeat(count.min(rows)));
                    }
                }
            } else if mode.contains(TermMode::ALT_SCREEN) {
                // Pagers and editors without mouse support scroll with the arrow keys.
                if mode.contains(TermMode::ALTERNATE_SCROLL) {
                    let key = if up { Key::ArrowUp } else { Key::ArrowDown };
                    let bytes = keys::encode(key, Modifiers::NONE, mode.contains(TermMode::APP_CURSOR), false).unwrap_or_default();
                    term.write(bytes.repeat(count.min(rows)));
                }
            } else {
                term.term.lock().scroll_display(Scroll::Delta(lines as i32));
            }
        }
    }

    // Links, with Ctrl/Cmd held: also in programs that use the mouse themselves.
    let mut linked = None;
    if mods.command
        && let Some(p) = response.hover_pos()
    {
        let (col, row, _) = cell_at(p);
        if let Some((cells, link)) = link_at(term, col, row, rows) {
            linked = Some(cells);
            if response.clicked() {
                out.open = Some(link);
            }
        }
    }

    if reports {
        for event in ui.input(|i| i.events.clone()) {
            match event {
                Event::PointerButton {
                    pos,
                    button,
                    pressed,
                    modifiers,
                } if response.hovered() || !pressed && term.view.reported.is_some() => {
                    // A click on a link is ours, both its press and its release.
                    if button == PointerButton::Primary {
                        if pressed {
                            term.view.link_pressed = linked.is_some();
                            if linked.is_some() {
                                continue;
                            }
                        } else if std::mem::take(&mut term.view.link_pressed) {
                            continue;
                        }
                    }
                    let (col, row, _) = cell_at(pos);
                    let code = match button {
                        PointerButton::Primary => 0,
                        PointerButton::Middle => 1,
                        PointerButton::Secondary => 2,
                        _ => continue,
                    };
                    term.view.reported = pressed.then_some((col, row));
                    if let Some(report) = keys::mouse(code, col, row, pressed, modifiers, sgr) {
                        term.write(report);
                    }
                }
                Event::PointerMoved(pos) if response.hovered() || response.dragged() => {
                    let (col, row, _) = cell_at(pos);
                    let down = ui.input(|i| {
                        [PointerButton::Primary, PointerButton::Middle, PointerButton::Secondary]
                            .iter()
                            .position(|b| i.pointer.button_down(*b))
                    });
                    let wanted = mode.contains(TermMode::MOUSE_MOTION) || mode.contains(TermMode::MOUSE_DRAG) && down.is_some();
                    if wanted && term.view.reported != Some((col, row)) {
                        term.view.reported = Some((col, row));
                        if let Some(report) = keys::mouse(32 + down.unwrap_or(3) as u8, col, row, true, mods, sgr) {
                            term.write(report);
                        }
                    }
                }
                _ => {}
            }
        }
        return linked;
    }

    // Selection: drag; double-click a word; triple-click a line; Shift+click extends.
    let point = |p: Pos2, offset: usize| {
        let (col, row, right) = cell_at(p);
        (
            viewport_to_point(offset, Point::new(row, Column(col))),
            if right { Side::Right } else { Side::Left },
        )
    };
    if let Some(p) = response.interact_pointer_pos()
        && linked.is_none()
    {
        let mut grid = term.term.lock();
        let offset = grid.grid().display_offset();
        let (pressed, origin_pos, down) = ui.input(|i| {
            (
                i.pointer.primary_pressed(),
                i.pointer.press_origin(),
                i.pointer.button_down(PointerButton::Primary),
            )
        });
        let kind = if response.triple_clicked() {
            Some(SelectionType::Lines)
        } else if response.double_clicked() {
            Some(SelectionType::Semantic)
        } else {
            None
        };
        if let Some(kind) = kind {
            let (at, side) = point(p, offset);
            grid.selection = Some(Selection::new(kind, at, side));
        } else if pressed && mods.shift && grid.selection.is_some() {
            let (at, side) = point(p, offset);
            if let Some(selection) = &mut grid.selection {
                selection.update(at, side);
            }
        } else if pressed {
            grid.selection = None;
        } else if response.drag_started_by(PointerButton::Primary) && !mods.shift {
            let (at, side) = point(origin_pos.unwrap_or(p), offset);
            grid.selection = Some(Selection::new(SelectionType::Simple, at, side));
            term.view.selecting = true;
        }
        if down && response.dragged_by(PointerButton::Primary) && term.view.selecting {
            // Past the edge: scroll there while the button is held.
            let edge = if p.y < origin.y {
                1
            } else if p.y > origin.y + rows as f32 * row_h {
                -1
            } else {
                0
            };
            if edge != 0 {
                grid.scroll_display(Scroll::Delta(edge));
            }
            let (at, side) = point(p, grid.grid().display_offset());
            if let Some(selection) = &mut grid.selection {
                selection.update(at, side);
            }
            drop(grid);
            if edge != 0 {
                ui.ctx().request_repaint_after(std::time::Duration::from_millis(30));
            }
        }
    }
    if response.drag_stopped() {
        term.view.selecting = false;
    }
    response.context_menu(|ui| {
        let selected = term.term.lock().selection.as_ref().is_some_and(|s| !s.is_empty());
        if ui.add_enabled(selected, egui::Button::new("Copy")).clicked() {
            copy(ui.ctx(), term);
        }
        if ui.button("Paste").clicked() {
            ui.ctx().memory_mut(|m| m.request_focus(response.id));
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::RequestPaste);
        }
        if ui.button("Select all").clicked() {
            select_all(term);
        }
        ui.separator();
        if ui.button("Clear").clicked() {
            term.clear();
        }
    });
    linked
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::terminal::Launch;
    use std::time::{Duration, Instant};

    struct Harness {
        ctx: egui::Context,
        term: Terminal,
        colors: Colors,
    }

    impl Harness {
        fn new(script: &str) -> Self {
            let ctx = egui::Context::default();
            ctx.global_style_mut(|s| {
                s.text_styles
                    .insert(egui::TextStyle::Name(crate::fonts::EDITOR_FAMILY.into()), FontId::monospace(13.0));
            });
            let launch = Launch {
                command: Some(("/bin/sh".into(), vec!["-c".into(), script.into()])),
                cwd: std::env::temp_dir(),
                ..Default::default()
            };
            let mut h = Self {
                term: Terminal::start(&ctx, launch).unwrap(),
                ctx,
                colors: Colors::new(&Palette::new(0), true),
            };
            // The focus asked for in one frame counts from the next.
            h.frame(vec![]);
            h
        }

        fn frame(&mut self, events: Vec<Event>) -> Output {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 320.0))),
                events,
                ..Default::default()
            };
            let mut result = Output::default();
            let (term, colors) = (&mut self.term, &self.colors);
            term.poll(colors);
            let mut output = self.ctx.run_ui(input, |ui| {
                result = show(ui, term, egui::Id::unique("test"), colors, true);
            });
            output.textures_delta.clear();
            result
        }

        fn wait(&mut self, what: &str, mut done: impl FnMut(&mut Self) -> bool) {
            let until = Instant::now() + Duration::from_secs(10);
            while !done(self) {
                assert!(Instant::now() < until, "{what}: {:?}", self.term.text());
                self.frame(vec![]);
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    fn key(key: Key) -> Event {
        Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }
    }

    #[test]
    fn typed_text_reaches_the_program_and_its_output_the_screen() {
        let mut h = Harness::new("read line; printf '\\033[31mgot\\033[0m <%s>\\n' \"$line\"; exit 3");
        assert!(h.frame(vec![]).focused);
        h.frame(vec![Event::Text("héllo".into()), key(Key::Enter)]);
        h.wait("output", |h| h.term.text().contains("got <héllo>"));
        h.wait("exit code", |h| h.term.exit_code() == Some(Some(3)));
        let red = h.colors.ansi[1];
        let screen = screen(&h.term, &h.colors);
        assert!(screen.runs.iter().any(|run| run.text.starts_with("got") && run.style.fg == red));
    }

    #[test]
    fn output_right_before_the_end_shows_also_when_the_screen_was_busy() {
        let mut h = Harness::new("read line; echo last words");
        h.frame(vec![]);
        {
            let _busy = h.term.term.lock();
            h.term.write("\r");
            std::thread::sleep(Duration::from_millis(500));
        }
        h.wait("output", |h| h.term.text().contains("last words"));
        h.wait("exit code", |h| h.term.exit_code() == Some(Some(0)));
    }

    #[test]
    fn the_program_sees_the_size_of_the_view() {
        let mut h = Harness::new("read line; stty size");
        h.frame(vec![key(Key::Enter)]);
        let (cols, rows) = h.term.size;
        assert!(cols > 40 && rows > 10);
        h.wait("size", |h| h.term.text().contains(&format!("{rows} {cols}")));
    }

    #[test]
    fn double_click_selects_a_word_and_wide_characters_keep_their_columns() {
        let mut h = Harness::new("printf '漢字 word end'; read line");
        h.wait("output", |h| h.term.text().contains("end"));
        let screen = screen(&h.term, &h.colors);
        let at = screen.runs.iter().find(|run| run.text.contains("word")).unwrap();
        assert_eq!(at.col + at.text.find("word").unwrap(), 5);
        // The text is at column 5 of the first row.
        let cell = 640.0 / (h.term.size.0 as f32 + 1.5);
        let pos = Pos2::new(6.0 + 6.5 * cell, 5.0);
        for pressed in [true, false, true, false] {
            h.frame(vec![
                Event::PointerMoved(pos),
                Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed,
                    modifiers: Modifiers::NONE,
                },
            ]);
        }
        assert_eq!(h.term.term.lock().selection_to_string().as_deref(), Some("word"));
    }

    #[test]
    fn a_line_waits_for_the_prompt_of_a_starting_shell() {
        // The flush at the start drops what was typed before it, as login shells do.
        let mut h = Harness::new(
            "sleep 0.3; stty -icanon min 0 time 0; cat >/dev/null; stty sane; printf '\\033[?2004h$ '; read line; echo \"ran $line\"",
        );
        h.term.run_line("my-command".into());
        h.wait("output", |h| h.term.text().contains("ran") && h.term.text().contains("my-command"));
    }

    fn click(h: &mut Harness, col: usize, row: usize) -> Option<Link> {
        let cell = h.ctx.fonts_mut(|f| {
            let font = FontId::monospace(13.0);
            let wide = f.layout_no_wrap("0".repeat(40), font.clone(), Color32::WHITE).size().x / 40.0;
            Vec2::new(wide, f.row_height(&font))
        });
        let pos = Pos2::new(6.0 + (col as f32 + 0.5) * cell.x, (row as f32 + 0.5) * cell.y);
        let button = |pressed| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::COMMAND,
        };
        h.frame(vec![Event::PointerMoved(pos)]);
        h.frame(vec![button(true)]);
        h.frame(vec![button(false)]).open
    }

    #[test]
    fn links_open_in_programs_that_use_the_mouse_and_where_marked() {
        // Mouse reports on, as opencode does; any report would end up on the screen.
        let mut h = Harness::new(concat!(
            "stty -echo -icanon; printf '\\033[?1003h\\033[?1006hSource/test.c:56\\n",
            "\\033]8;;file:///tmp/a%%20b.c#L7\\033\\\\here\\033]8;;\\033\\\\\\n",
            "\\033]8;;file:///tmp/x.c\\033\\\\x.c:9\\033]8;;\\033\\\\\\nready'; read -r line; sleep 20"
        ));
        h.wait("output", |h| h.term.text().contains("ready"));
        h.frame(vec![Event::ModifiersChanged(Modifiers::COMMAND)]);
        let file = |path: &str, line| {
            Some(Link::File {
                path: path.into(),
                line,
                col: 0,
            })
        };
        assert_eq!(click(&mut h, 3, 0), file("Source/test.c", 55));
        assert_eq!(click(&mut h, 1, 1), file("/tmp/a b.c", 6));
        assert_eq!(click(&mut h, 1, 2), file("/tmp/x.c", 8));
        assert_eq!(click(&mut h, 2, 3), None);
        assert!(!h.term.view.link_pressed);
    }

    #[test]
    fn knows_the_folder_the_program_moved_to() {
        let mut h = Harness::new("cd /usr/bin; echo moved; sleep 20");
        h.wait("cd", |h| h.term.text().contains("moved"));
        assert_eq!(h.term.current_dir(), std::fs::canonicalize("/usr/bin").ok());
        h.term.stop();
        assert_eq!(h.term.current_dir(), None);
    }

    #[test]
    fn knows_whether_a_command_runs_in_the_shell() {
        // The user's shell, on macOS behind `login`, and one that is started directly.
        for command in [None, Some(("/bin/sh".to_owned(), vec!["-i".to_owned()]))] {
            let mut h = Harness::new("");
            let launch = Launch {
                command,
                cwd: std::env::temp_dir(),
                ..Default::default()
            };
            h.term = Terminal::start(&h.ctx, launch).unwrap();
            h.term.run_line("echo ready; sleep 30".into());
            h.wait("command", |h| h.term.command().as_deref() == Some("sleep"));
            h.term.write("\x03");
            h.wait("prompt", |h| h.term.command().is_none());
            assert!(h.term.running());
        }
    }

    #[test]
    fn stopping_ends_the_program_and_keeps_its_output() {
        let mut h = Harness::new("echo started; sleep 60");
        h.wait("output", |h| h.term.text().contains("started"));
        assert!(h.term.running());
        h.term.stop();
        assert_eq!(h.term.exit_code(), Some(None));
        assert!(h.term.text().contains("started"));
    }
}
