//! Image tabs: PNG, JPEG, GIF (first frame), WebP and BMP files shown as pictures instead of
//! hex. Decoded on a background thread; fit to the tab or zoomed (Ctrl/Cmd+wheel or pinch at
//! the pointer, + / - / 0 keys), dragged to pan, reloaded when the file changes on disk.
//!
//! Changed images in source control and file history open as a picture comparison: side by
//! side, swipe, onion skin, or the changed pixels highlighted. Both sides share zoom and pan.

use super::*;
use crate::hex::{Pair, Source};
use egui::{Align2, Pos2, Rect, Vec2, pos2, vec2};
use image::RgbaImage;
use std::time::SystemTime;

/// Extensions opened as images (the formats the `image` crate is built with).
const EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "gif", "webp", "bmp"];

const MIN_ZOOM: f32 = 0.01;
const MAX_ZOOM: f32 = 64.0;
/// Side of one checkerboard square behind transparent pixels, in points.
const CHECKER: f32 = 8.0;
/// Gap between the two panes of the side-by-side comparison.
const PANE_GAP: f32 = 6.0;
/// Changed pixels in the difference view.
const CHANGED: [u8; 4] = [255, 0, 160, 255];

fn has_image_extension(path: &Path) -> bool {
    let ext = path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase);
    ext.is_some_and(|e| EXTENSIONS.contains(&e.as_str()))
}

/// An image file by its extension and its first bytes (a mislabeled file stays in the hex view).
pub(super) fn is_image(path: &Path, sample: &[u8]) -> bool {
    has_image_extension(path)
        && image::guess_format(sample).is_ok_and(|f| image::ImageFormat::from_path(path).is_ok_and(|by_name| by_name == f))
}

/// The tab for a binary change from source control or history: a picture comparison when every
/// side that exists is an image, else the hex comparison. Runs on a worker (reads the headers).
pub(super) fn comparison_tab(path: PathBuf, title: String, pair: Pair, labels: (String, String), ctx: &egui::Context) -> Tab {
    let looks_like_image =
        |source: &Source| source.size == 0 || source.read(0..source.size.min(64)).is_ok_and(|head| is_image(&path, &head));
    if has_image_extension(&path) && pair.size() > 0 && looks_like_image(&pair.left) && looks_like_image(&pair.right) {
        Tab::Image(Box::new(Viewer::comparison(path, title, pair, labels, ctx)))
    } else {
        Tab::Hex(Box::new(hex_view::Viewer::comparison(path, title, pair, labels, ctx)))
    }
}

/// Size and modification time: an unchanged file is not decoded again.
type Stamp = (u64, Option<SystemTime>);

fn stamp(path: &Path) -> std::io::Result<Stamp> {
    let meta = std::fs::metadata(path)?;
    Ok((meta.len(), meta.modified().ok()))
}

/// Pixels for a texture, and the image's own size (the pixels are scaled down when wider or
/// taller than the GPU allows).
struct Pixels {
    image: egui::ColorImage,
    width: u32,
    height: u32,
}

fn pixels(rgba: &RgbaImage, max_side: usize) -> Pixels {
    let (width, height) = rgba.dimensions();
    let max_side = max_side.max(1) as u32;
    let longest = width.max(height);
    let scaled;
    let shown = if longest > max_side {
        let w = (u64::from(width) * u64::from(max_side) / u64::from(longest)).max(1) as u32;
        let h = (u64::from(height) * u64::from(max_side) / u64::from(longest)).max(1) as u32;
        scaled = image::imageops::resize(rgba, w, h, image::imageops::FilterType::Triangle);
        &scaled
    } else {
        rgba
    };
    Pixels {
        image: egui::ColorImage::from_rgba_unmultiplied([shown.width() as usize, shown.height() as usize], shown.as_raw()),
        width,
        height,
    }
}

fn decode(bytes: &[u8]) -> Result<RgbaImage, String> {
    image::load_from_memory(bytes)
        .map(|image| image.to_rgba8())
        .map_err(|err| err.to_string())
}

/// The two images over each other (top-left aligned): changed pixels in magenta, the rest a
/// faint gray copy of the new image. Returns the image and how many pixels differ.
fn difference(old: &RgbaImage, new: &RgbaImage) -> (RgbaImage, u64) {
    let (width, height) = (old.width().max(new.width()), old.height().max(new.height()));
    let mut changed = 0;
    let out = RgbaImage::from_fn(width, height, |x, y| {
        let a = old.get_pixel_checked(x, y).map(|p| p.0);
        let b = new.get_pixel_checked(x, y).map(|p| p.0);
        let transparent = |p: Option<[u8; 4]>| p.is_none_or(|p| p[3] == 0);
        if a == b || (transparent(a) && transparent(b)) {
            let [r, g, b, alpha] = b.unwrap_or_default();
            let luma = ((u32::from(r) * 3 + u32::from(g) * 6 + u32::from(b)) / 10) as u8;
            image::Rgba([luma, luma, luma, alpha / 4])
        } else {
            changed += 1;
            image::Rgba(CHANGED)
        }
    });
    (out, changed)
}

/// What a worker decoded: one side for a file, two (each possibly absent: added or deleted)
/// for a comparison.
struct Loaded {
    sides: Vec<Option<Pixels>>,
    bytes: Vec<u64>,
    /// The difference image and how many of its pixels changed.
    difference: Option<(Pixels, u64)>,
    stamp: Option<Stamp>,
}

fn load_file(path: &Path, max_side: usize) -> Result<Loaded, String> {
    let stamp = stamp(path).map_err(|err| err.to_string())?;
    let bytes = std::fs::read(path).map_err(|err| err.to_string())?;
    let rgba = decode(&bytes)?;
    Ok(Loaded {
        sides: vec![Some(pixels(&rgba, max_side))],
        bytes: vec![bytes.len() as u64],
        difference: None,
        stamp: Some(stamp),
    })
}

fn read_source(source: &Source) -> Result<Vec<u8>, String> {
    source.read(0..source.size).map_err(|err| err.to_string())
}

fn load_pair(pair: &Pair, labels: &(String, String), max_side: usize) -> Result<Loaded, String> {
    let side = |source: &Source, label: &str| -> Result<Option<RgbaImage>, String> {
        if source.size == 0 {
            return Ok(None);
        }
        decode(&read_source(source)?).map(Some).map_err(|err| format!("{label}: {err}"))
    };
    let old = side(&pair.left, &labels.0)?;
    let new = side(&pair.right, &labels.1)?;
    let difference = old.as_ref().zip(new.as_ref()).map(|(old, new)| {
        let (image, changed) = difference(old, new);
        (pixels(&image, max_side), changed)
    });
    Ok(Loaded {
        sides: vec![
            old.as_ref().map(|image| pixels(image, max_side)),
            new.as_ref().map(|image| pixels(image, max_side)),
        ],
        bytes: vec![pair.left.size, pair.right.size],
        difference,
        stamp: None,
    })
}

/// One decoded image on the GPU.
struct Picture {
    texture: egui::TextureHandle,
    /// The image's own size in pixels.
    size: Vec2,
}

struct Side {
    /// None: the file doesn't exist on this side (added or deleted).
    picture: Option<Picture>,
    bytes: u64,
}

enum State {
    Loading,
    Ready,
    Failed(String),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    SideBySide,
    Swipe,
    Onion,
    Difference,
}

impl Mode {
    const ALL: [Self; 4] = [Self::SideBySide, Self::Swipe, Self::Onion, Self::Difference];

    fn label(self) -> &'static str {
        match self {
            Self::SideBySide => "Side by side",
            Self::Swipe => "Swipe",
            Self::Onion => "Onion skin",
            Self::Difference => "Difference",
        }
    }

    fn hint(self) -> &'static str {
        match self {
            Self::SideBySide => "Both images next to each other, zoomed and panned together",
            Self::Swipe => "The old image left of the divider, the new one right of it: drag the divider",
            Self::Onion => "The new image over the old one, as transparent as the slider says",
            Self::Difference => "Changed pixels in magenta over a faint copy of the new image",
        }
    }
}

struct Comparison {
    pair: Pair,
    labels: (String, String),
    mode: Mode,
    /// Swipe divider, as a fraction of the images' width.
    swipe: f32,
    /// Onion skin: opacity of the new image.
    opacity: f32,
    /// The divider is being dragged (instead of panning).
    swiping: bool,
    difference: Option<(Picture, u64)>,
}

pub(super) struct Viewer {
    pub(super) path: PathBuf,
    pub(super) title: String,
    state: State,
    sides: Vec<Side>,
    compare: Option<Box<Comparison>>,
    stamp: Option<Stamp>,
    /// `Ok(None)`: a reload found the file unchanged.
    rx: Option<Receiver<Result<Option<Loaded>, String>>>,
    /// None fits the images in the view (never enlarging them); otherwise screen points per image pixel.
    zoom: Option<f32>,
    /// Offset of the images' center from the view's (each pane's) center.
    pan: Vec2,
    checker: Option<egui::TextureHandle>,
    copying: Option<Receiver<Result<arboard::ImageData<'static>, String>>>,
    /// For the status line: the result of a copy.
    pub(super) message: Option<String>,
}

impl Viewer {
    fn new(path: PathBuf, title: String, compare: Option<Box<Comparison>>) -> Self {
        Self {
            path,
            title,
            state: State::Loading,
            sides: Vec::new(),
            compare,
            stamp: None,
            rx: None,
            zoom: None,
            pan: Vec2::ZERO,
            checker: None,
            copying: None,
            message: None,
        }
    }

    pub(super) fn open(path: PathBuf, ctx: &egui::Context) -> Self {
        let title = format!("{} (Image)", dir_name(&path));
        let mut viewer = Self::new(path, title, None);
        viewer.reload(ctx);
        viewer
    }

    pub(super) fn comparison(path: PathBuf, title: String, pair: Pair, labels: (String, String), ctx: &egui::Context) -> Self {
        let max_side = ctx.input(|i| i.max_texture_side);
        let (job_pair, job_labels) = (pair.clone(), labels.clone());
        let mut viewer = Self::new(
            path,
            title,
            Some(Box::new(Comparison {
                pair,
                labels,
                mode: Mode::SideBySide,
                swipe: 0.5,
                opacity: 0.5,
                swiping: false,
                difference: None,
            })),
        );
        viewer.rx = Some(background(ctx, move || load_pair(&job_pair, &job_labels, max_side).map(Some)));
        viewer
    }

    pub(super) fn comparing(&self) -> bool {
        self.compare.is_some()
    }

    pub(super) fn is_file(&self, path: &Path) -> bool {
        !self.comparing() && self.path == path
    }

    /// Decode the file again if its size or modification time changed (not for comparisons).
    pub(super) fn reload(&mut self, ctx: &egui::Context) {
        if self.rx.is_some() || self.comparing() {
            return;
        }
        let (path, known) = (self.path.clone(), self.stamp);
        let max_side = ctx.input(|i| i.max_texture_side);
        self.rx = Some(background(ctx, move || {
            if known.is_some() && stamp(&path).ok() == known {
                return Ok(None);
            }
            load_file(&path, max_side).map(Some)
        }));
    }

    fn poll(&mut self, ctx: &egui::Context) {
        match receive(&mut self.rx) {
            Some(Ok(Some(loaded))) => self.loaded(ctx, loaded),
            Some(Ok(None)) => {}
            Some(Err(err)) => {
                self.stamp = None;
                self.state = State::Failed(err);
            }
            None if self.rx.is_none() && matches!(self.state, State::Loading) => {
                self.state = State::Failed("the image could not be read".into());
            }
            None => {}
        }
        if let Some(result) = receive(&mut self.copying) {
            self.message = Some(match result.and_then(notes::copy_image) {
                Ok(()) => "Copied the image".into(),
                Err(err) => format!("Copy image failed: {err}"),
            });
        }
    }

    fn loaded(&mut self, ctx: &egui::Context, loaded: Loaded) {
        let options = egui::TextureOptions {
            // Sharp pixels when zoomed in, smooth when zoomed out.
            magnification: egui::TextureFilter::Nearest,
            minification: egui::TextureFilter::Linear,
            wrap_mode: egui::TextureWrapMode::ClampToEdge,
            mipmap_mode: Some(egui::TextureFilter::Linear),
        };
        let name = self.path.to_string_lossy().into_owned();
        let upload = |pixels: Pixels, suffix: &str| Picture {
            size: vec2(pixels.width as f32, pixels.height as f32),
            texture: ctx.load_texture(format!("{name}{suffix}"), pixels.image, options),
        };
        let sides: Vec<Side> = loaded
            .sides
            .into_iter()
            .zip(loaded.bytes)
            .enumerate()
            .map(|(i, (pixels, bytes))| Side {
                picture: pixels.map(|pixels| upload(pixels, &format!("#{i}"))),
                bytes,
            })
            .collect();
        let sizes = |sides: &[Side]| sides.iter().map(|s| s.picture.as_ref().map(|p| p.size)).collect::<Vec<_>>();
        if sizes(&self.sides) != sizes(&sides) {
            self.zoom = None;
            self.pan = Vec2::ZERO;
        }
        self.sides = sides;
        if let Some(compare) = &mut self.compare {
            compare.difference = loaded.difference.map(|(pixels, changed)| (upload(pixels, "#difference"), changed));
        }
        self.stamp = loaded.stamp;
        self.state = State::Ready;
    }

    fn checker(&mut self, ctx: &egui::Context) -> egui::TextureId {
        let dark = ctx.global_style().visuals.dark_mode;
        let (a, b) = if dark {
            (Color32::from_gray(58), Color32::from_gray(74))
        } else {
            (Color32::from_gray(255), Color32::from_gray(222))
        };
        self.checker
            .get_or_insert_with(|| {
                let pixels = egui::ColorImage::new([2, 2], vec![a, b, b, a]);
                let options = egui::TextureOptions {
                    wrap_mode: egui::TextureWrapMode::Repeat,
                    ..egui::TextureOptions::NEAREST
                };
                ctx.load_texture(if dark { "image-checker-dark" } else { "image-checker-light" }, pixels, options)
            })
            .id()
    }

    /// The area every side's image covers, in image pixels (they are drawn top-left aligned).
    fn content(&self) -> Vec2 {
        self.sides
            .iter()
            .filter_map(|side| side.picture.as_ref().map(|p| p.size))
            .fold(Vec2::ZERO, Vec2::max)
            .max(Vec2::splat(1.0))
    }

    /// Screen points per image pixel; `fit` for the whole image in `view`, never above 100%.
    fn scale(&self, view: Vec2) -> f32 {
        self.zoom.unwrap_or_else(|| self.fit(view))
    }

    fn fit(&self, view: Vec2) -> f32 {
        let content = self.content();
        (view.x / content.x).min(view.y / content.y).clamp(MIN_ZOOM, 1.0)
    }

    /// Zoom to `zoom`, keeping the image point under `anchor` (relative to the view's center) still.
    fn zoom_to(&mut self, zoom: f32, view: Vec2, anchor: Vec2) {
        let old = self.scale(view);
        let zoom = zoom.clamp(MIN_ZOOM, MAX_ZOOM);
        let point = anchor - self.pan;
        self.pan = anchor - point * (zoom / old);
        self.zoom = Some(zoom);
    }

    fn fit_to_view(&mut self) {
        self.zoom = None;
        self.pan = Vec2::ZERO;
    }

    /// Keep the images in view: centered along a side they don't fill, edges never inside the view otherwise.
    fn clamp_pan(&mut self, view: Vec2, shown: Vec2) {
        let limit = ((shown - view) * 0.5).max(Vec2::ZERO);
        self.pan = self.pan.clamp(-limit, limit);
    }

    fn mode(&self) -> Option<Mode> {
        self.compare.as_ref().map(|c| c.mode)
    }

    /// Pane rectangles: two for side by side, else the whole canvas.
    fn panes(&self, rect: Rect) -> Vec<Rect> {
        if self.mode() == Some(Mode::SideBySide) {
            let half = (rect.width() - PANE_GAP) / 2.0;
            vec![
                Rect::from_min_size(rect.min, vec2(half, rect.height())),
                Rect::from_min_size(pos2(rect.max.x - half, rect.min.y), vec2(half, rect.height())),
            ]
        } else {
            vec![rect]
        }
    }

    pub(super) fn show(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        self.poll(&ctx);
        match &self.state {
            State::Ready => {}
            State::Loading => {
                ui.centered_and_justified(|ui| ui.spinner());
                return;
            }
            State::Failed(err) => {
                ui.centered_and_justified(|ui| ui.label(format!("Could not show {}: {err}", self.path.display())));
                return;
            }
        }

        let available = ui.available_rect_before_wrap();
        let toolbar = ui.horizontal(|ui| self.toolbar(ui, available.size())).response.rect;
        let top = toolbar.bottom() + ui.spacing().item_spacing.y;
        let rect = Rect::from_min_max(
            pos2(available.left(), top),
            available.max.max(pos2(available.left() + 1.0, top + 1.0)),
        );
        let response = ui.allocate_rect(rect, egui::Sense::click_and_drag());
        let panes = self.panes(rect);
        let view = panes[0].size();
        let content = self.content();
        let origin = |viewer: &Self, pane: Rect| pane.center() + viewer.pan - content * viewer.scale(view) * 0.5;

        // Swipe: dragging near the divider moves it instead of panning.
        let divider = |viewer: &Self| {
            let compare = viewer.compare.as_ref()?;
            (compare.mode == Mode::Swipe).then(|| origin(viewer, rect).x + compare.swipe * content.x * viewer.scale(view))
        };
        if response.drag_started()
            && let (Some(x), Some(pointer)) = (divider(self), response.interact_pointer_pos())
            && let Some(compare) = &mut self.compare
        {
            compare.swiping = (pointer.x - x).abs() <= 8.0;
        }
        let swiping = self.compare.as_ref().is_some_and(|c| c.swiping && c.mode == Mode::Swipe);
        if swiping {
            if let Some(pointer) = response.interact_pointer_pos() {
                let (left, width) = (origin(self, rect).x, content.x * self.scale(view));
                if let Some(compare) = &mut self.compare {
                    compare.swipe = ((pointer.x - left) / width).clamp(0.0, 1.0);
                }
            }
            if response.drag_stopped()
                && let Some(compare) = &mut self.compare
            {
                compare.swiping = false;
            }
        } else {
            self.navigate(ui, &response, &panes);
        }
        let shown = content * self.scale(view);
        self.clamp_pan(view, shown);

        let checker = self.checker(&ctx);
        let scale = self.scale(view);
        let painter = ui.painter_at(rect);
        let visuals = ui.visuals().clone();
        match self.mode() {
            None => {
                if let Some(picture) = self.sides.first().and_then(|s| s.picture.as_ref()) {
                    draw(&painter, checker, origin(self, rect), scale, picture, Color32::WHITE, true);
                }
            }
            Some(Mode::SideBySide) => {
                for (i, pane) in panes.iter().enumerate() {
                    let painter = painter.with_clip_rect(*pane);
                    painter.rect_filled(*pane, 0.0, visuals.extreme_bg_color);
                    match self.sides.get(i).and_then(|s| s.picture.as_ref()) {
                        Some(picture) => draw(&painter, checker, origin(self, *pane), scale, picture, Color32::WHITE, true),
                        None => {
                            painter.text(
                                pane.center(),
                                Align2::CENTER_CENTER,
                                if i == 0 { "No image (added)" } else { "No image (deleted)" },
                                egui::FontId::proportional(14.0),
                                visuals.weak_text_color(),
                            );
                        }
                    }
                    tag(
                        &painter,
                        &visuals,
                        pane.left_top() + vec2(6.0, 6.0),
                        Align2::LEFT_TOP,
                        &self.side_label(i),
                    );
                }
            }
            Some(mode) => {
                let at = origin(self, rect);
                let old = self.sides.first().and_then(|s| s.picture.as_ref());
                let new = self.sides.get(1).and_then(|s| s.picture.as_ref());
                let compare = self.compare.as_ref().expect("comparing");
                match mode {
                    Mode::Swipe => {
                        let x = at.x + compare.swipe * content.x * scale;
                        let (left, right) = rect.split_left_right_at_x(x.clamp(rect.left(), rect.right()));
                        if let Some(old) = old {
                            draw(&painter.with_clip_rect(left), checker, at, scale, old, Color32::WHITE, true);
                        }
                        if let Some(new) = new {
                            draw(&painter.with_clip_rect(right), checker, at, scale, new, Color32::WHITE, true);
                        }
                        if rect.x_range().contains(x) {
                            let span = (at.y.max(rect.top()))..=((at.y + content.y * scale).min(rect.bottom()));
                            painter.vline(x, span, egui::Stroke::new(2.0, visuals.selection.stroke.color));
                            painter.circle_filled(
                                pos2(x, rect.center().y.clamp(at.y, at.y + content.y * scale)),
                                6.0,
                                visuals.selection.stroke.color,
                            );
                        }
                        if response.hovered()
                            && let Some(pointer) = response.hover_pos()
                            && ((pointer.x - x).abs() <= 8.0 || swiping)
                        {
                            ctx.set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
                        }
                    }
                    Mode::Onion => {
                        if let Some(old) = old {
                            draw(&painter, checker, at, scale, old, Color32::WHITE, true);
                        }
                        if let Some(new) = new {
                            draw(
                                &painter,
                                checker,
                                at,
                                scale,
                                new,
                                Color32::WHITE.gamma_multiply(compare.opacity),
                                old.is_none(),
                            );
                        }
                    }
                    Mode::Difference | Mode::SideBySide => match &compare.difference {
                        Some((picture, _)) => draw(&painter, checker, at, scale, picture, Color32::WHITE, true),
                        None => {
                            painter.text(
                                rect.center(),
                                Align2::CENTER_CENTER,
                                "Only one side has an image",
                                egui::FontId::proportional(14.0),
                                visuals.weak_text_color(),
                            );
                        }
                    },
                }
                tag(
                    &painter,
                    &visuals,
                    rect.left_top() + vec2(6.0, 6.0),
                    Align2::LEFT_TOP,
                    &self.side_label(0),
                );
                tag(
                    &painter,
                    &visuals,
                    rect.right_top() + vec2(-6.0, 6.0),
                    Align2::RIGHT_TOP,
                    &self.side_label(1),
                );
            }
        }
        if !swiping {
            if response.dragged() {
                ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
            } else if response.hovered()
                && (shown.x > view.x || shown.y > view.y)
                && ctx.output(|o| o.cursor_icon) == egui::CursorIcon::Default
            {
                ctx.set_cursor_icon(egui::CursorIcon::Grab);
            }
        }
        self.context_menu(&ctx, &response, view);
    }

    /// "HEAD · 640 × 480 · 12.3 KB"
    fn side_label(&self, i: usize) -> String {
        let name = self.compare.as_ref().map_or("", |c| if i == 0 { &c.labels.0 } else { &c.labels.1 });
        match self.sides.get(i) {
            Some(Side { picture: Some(p), bytes }) => format!("{name} · {} × {} · {}", p.size.x, p.size.y, human_size(*bytes)),
            _ => format!("{name} · none"),
        }
    }

    fn toolbar(&mut self, ui: &mut egui::Ui, available: Vec2) {
        // The view the images are fitted to (an estimate before the canvas is laid out).
        let view = match self.mode() {
            Some(Mode::SideBySide) => vec2((available.x - PANE_GAP) / 2.0, available.y),
            _ => available,
        };
        if let Some(compare) = &mut self.compare {
            for mode in Mode::ALL {
                if ui
                    .selectable_label(compare.mode == mode, mode.label())
                    .on_hover_text(mode.hint())
                    .clicked()
                    && compare.mode != mode
                {
                    compare.mode = mode;
                    self.zoom = None;
                    self.pan = Vec2::ZERO;
                }
            }
            match compare.mode {
                Mode::Swipe => {
                    ui.add(egui::Slider::new(&mut compare.swipe, 0.0..=1.0).show_value(false));
                }
                Mode::Onion => {
                    ui.add(egui::Slider::new(&mut compare.opacity, 0.0..=1.0).show_value(false))
                        .on_hover_text("Opacity of the new image");
                }
                Mode::Difference => {
                    let text = match &compare.difference {
                        Some((_, 0)) => "Identical pixels".to_owned(),
                        Some((picture, changed)) => {
                            let total = (picture.size.x * picture.size.y).max(1.0);
                            format!("{changed} pixels differ ({:.2}%)", *changed as f32 * 100.0 / total)
                        }
                        None => String::new(),
                    };
                    ui.label(RichText::new(text).weak());
                }
                Mode::SideBySide => {}
            }
        } else if let Some(Side { picture: Some(p), bytes }) = self.sides.first() {
            ui.label(RichText::new(format!("{} × {}", p.size.x, p.size.y)).weak());
            ui.label(RichText::new(human_size(*bytes)).weak());
        }
        ui.separator();
        let scale = self.scale(view);
        if ui.small_button(ic::MINUS).on_hover_text("Zoom out (-)").clicked() {
            self.zoom_to(scale / 1.25, view, Vec2::ZERO);
        }
        ui.label(format!("{:.0}%", scale * 100.0));
        if ui.small_button(ic::PLUS).on_hover_text("Zoom in (+)").clicked() {
            self.zoom_to(scale * 1.25, view, Vec2::ZERO);
        }
        if ui
            .selectable_label(self.zoom.is_none(), "Fit")
            .on_hover_text("Fit to the tab (0)")
            .clicked()
        {
            self.fit_to_view();
        }
        if ui
            .selectable_label(self.zoom == Some(1.0), "100%")
            .on_hover_text("Actual size (1)")
            .clicked()
        {
            self.zoom_to(1.0, view, Vec2::ZERO);
        }
    }

    /// Zoom (wheel with Ctrl/Cmd, pinch, keys, double-click) and pan (drag, wheel) the panes together.
    fn navigate(&mut self, ui: &egui::Ui, response: &egui::Response, panes: &[Rect]) {
        let view = panes[0].size();
        // Relative to the center of the pane under the pointer.
        let anchor = |pointer: Option<Pos2>| {
            pointer.map_or(Vec2::ZERO, |p| {
                let pane = panes.iter().find(|pane| pane.contains(p)).unwrap_or(&panes[0]);
                p - pane.center()
            })
        };
        if response.hovered() {
            let (zoom, scroll, pointer) = ui.input(|i| (i.zoom_delta(), i.smooth_scroll_delta(), i.pointer.hover_pos()));
            if zoom != 1.0 {
                self.zoom_to(self.scale(view) * zoom, view, anchor(pointer));
            } else if scroll != Vec2::ZERO && self.zoom.is_some() {
                self.pan += scroll;
            }
        }
        let other_focus = ui.memory(|m| m.focused().is_some_and(|id| id != response.id));
        if (response.has_focus() || response.hovered()) && !other_focus {
            let keys = ui.input(|i| {
                [
                    i.key_pressed(egui::Key::Plus) || i.key_pressed(egui::Key::Equals),
                    i.key_pressed(egui::Key::Minus),
                    i.key_pressed(egui::Key::Num0),
                    i.key_pressed(egui::Key::Num1),
                ]
            });
            let scale = self.scale(view);
            match keys {
                [true, ..] => self.zoom_to(scale * 1.25, view, Vec2::ZERO),
                [_, true, ..] => self.zoom_to(scale / 1.25, view, Vec2::ZERO),
                [_, _, true, _] => self.fit_to_view(),
                [.., true] => self.zoom_to(1.0, view, Vec2::ZERO),
                _ => {}
            }
        }
        if response.dragged() {
            self.pan += response.drag_delta();
        }
        if response.double_clicked() {
            if self.zoom.is_none() {
                self.zoom_to(1.0, view, anchor(response.interact_pointer_pos()));
            } else {
                self.fit_to_view();
            }
        }
        if response.clicked() {
            response.request_focus();
        }
    }

    fn context_menu(&mut self, ctx: &egui::Context, response: &egui::Response, view: Vec2) {
        response.context_menu(|ui| {
            match &self.compare {
                None => {
                    if ui.button("Copy image").clicked() {
                        let path = self.path.clone();
                        self.copying = Some(background(ctx, move || markdown_preview::clipboard_image(&path)));
                        ui.close();
                    }
                    if ui.button("Copy image file").clicked() {
                        self.message = notes::copy_files(std::slice::from_ref(&self.path))
                            .err()
                            .map(|err| format!("Copy failed: {err}"));
                        ui.close();
                    }
                }
                Some(compare) => {
                    for (source, label) in [(&compare.pair.left, &compare.labels.0), (&compare.pair.right, &compare.labels.1)] {
                        if ui
                            .add_enabled(source.size > 0, egui::Button::new(format!("Copy {label} image")))
                            .clicked()
                        {
                            let source = source.clone();
                            self.copying = Some(background(ctx, move || {
                                let rgba = decode(&read_source(&source)?)?;
                                Ok(arboard::ImageData {
                                    width: rgba.width() as usize,
                                    height: rgba.height() as usize,
                                    bytes: rgba.into_raw().into(),
                                })
                            }));
                            ui.close();
                        }
                    }
                }
            }
            ui.separator();
            if ui.button("Fit to tab").clicked() {
                self.fit_to_view();
                ui.close();
            }
            if ui.button("Actual size").clicked() {
                self.zoom_to(1.0, view, Vec2::ZERO);
                ui.close();
            }
        });
    }
}

/// An image with its top-left corner at `origin`, over a checkerboard where it is transparent.
fn draw(painter: &egui::Painter, checker: egui::TextureId, origin: Pos2, scale: f32, picture: &Picture, tint: Color32, with_checker: bool) {
    let rect = Rect::from_min_size(origin, picture.size * scale);
    let visible = rect.intersect(painter.clip_rect());
    if !visible.is_positive() {
        return;
    }
    if with_checker {
        // Only the visible part of the checkerboard, its squares fixed to the image.
        let uv = Rect::from_min_max(
            ((visible.min - rect.min) / CHECKER).to_pos2(),
            ((visible.max - rect.min) / CHECKER).to_pos2(),
        );
        painter.image(checker, visible, uv, Color32::WHITE);
    }
    painter.image(picture.texture.id(), rect, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), tint);
}

/// A small label on a background, readable over any image.
fn tag(painter: &egui::Painter, visuals: &egui::Visuals, at: Pos2, align: Align2, text: &str) {
    let galley = painter.layout_no_wrap(text.to_owned(), egui::FontId::proportional(12.0), visuals.strong_text_color());
    let rect = align.anchor_size(at, galley.size() + vec2(8.0, 4.0));
    painter.rect_filled(rect, 3.0, visuals.extreme_bg_color.gamma_multiply(0.85));
    painter.galley(rect.min + vec2(4.0, 2.0), galley, visuals.strong_text_color());
}

fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} bytes");
    }
    let mut size = bytes as f64 / 1024.0;
    let mut unit = 0;
    while size >= 1024.0 && unit + 1 < UNITS.len() {
        size /= 1024.0;
        unit += 1;
    }
    format!("{size:.1} {}", UNITS[unit])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("edittr-image-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn png_bytes(w: u32, h: u32, changed: Option<(u32, u32)>) -> Vec<u8> {
        let image = RgbaImage::from_fn(w, h, |x, y| {
            if Some((x, y)) == changed {
                image::Rgba([0, 0, 0, 255])
            } else {
                image::Rgba([200, 200, 200, 255])
            }
        });
        let mut bytes = std::io::Cursor::new(Vec::new());
        image.write_to(&mut bytes, image::ImageFormat::Png).unwrap();
        bytes.into_inner()
    }

    fn png(dir: &Path, name: &str, w: u32, h: u32) -> PathBuf {
        let file = dir.join(name);
        std::fs::write(&file, png_bytes(w, h, None)).unwrap();
        file
    }

    fn wait(viewer: &mut Viewer, ctx: &egui::Context) {
        let deadline = Instant::now() + std::time::Duration::from_secs(10);
        while matches!(viewer.state, State::Loading) && Instant::now() < deadline {
            viewer.poll(ctx);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(matches!(viewer.state, State::Ready), "not loaded");
    }

    /// Draw a frame of 400 × 300 with these events.
    fn frame(ctx: &egui::Context, viewer: &mut Viewer, events: Vec<egui::Event>) {
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(400.0, 300.0))),
                events,
                ..Default::default()
            },
            |ui| viewer.show(ui),
        );
        output.textures_delta.clear();
    }

    #[test]
    fn recognizes_images_by_name_and_content() {
        let dir = temp("kind");
        let file = png(&dir, "a.png", 3, 2);
        let bytes = std::fs::read(&file).unwrap();
        assert!(is_image(&file, &bytes));
        assert!(!is_image(&dir.join("a.bin"), &bytes));
        assert!(!is_image(&dir.join("a.jpg"), &bytes)); // a PNG named .jpg: hex view
        assert!(!is_image(&file, b"not a png"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn decodes_scales_down_to_the_texture_limit_and_skips_unchanged_files() {
        let dir = temp("decode");
        let file = png(&dir, "wide.png", 300, 100);
        let loaded = load_file(&file, 150).unwrap();
        let pixels = loaded.sides[0].as_ref().unwrap();
        assert_eq!((pixels.width, pixels.height), (300, 100));
        assert_eq!(pixels.image.size, [150, 50]);

        let ctx = egui::Context::default();
        let mut viewer = Viewer::open(file.clone(), &ctx);
        wait(&mut viewer, &ctx);
        assert_eq!(viewer.content(), vec2(300.0, 100.0));
        assert_eq!(viewer.fit(vec2(150.0, 1000.0)), 0.5);
        assert_eq!(viewer.fit(vec2(1000.0, 1000.0)), 1.0, "small images are not enlarged");

        viewer.zoom = Some(1.0);
        viewer.zoom_to(2.0, vec2(100.0, 100.0), vec2(10.0, 0.0));
        assert_eq!(viewer.zoom, Some(2.0));
        assert_eq!(viewer.pan, vec2(-10.0, 0.0), "the pixel under the pointer stays put");

        // Drawn fitted, then zoomed in (pinch, or Ctrl/Cmd+wheel) over the image.
        viewer.fit_to_view();
        frame(&ctx, &mut viewer, vec![egui::Event::PointerMoved(pos2(200.0, 150.0))]);
        frame(
            &ctx,
            &mut viewer,
            vec![egui::Event::PointerMoved(pos2(200.0, 150.0)), egui::Event::Zoom(2.0)],
        );
        assert!(viewer.zoom.is_some_and(|z| z > 1.0), "zoomed: {:?}", viewer.zoom);

        viewer.reload(&ctx);
        let unchanged = viewer.rx.take().unwrap().recv().unwrap();
        assert!(matches!(unchanged, Ok(None)));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn source_control_image_changes_open_as_a_picture_comparison() {
        let ctx = egui::Context::default();
        let labels = ("Index".to_owned(), "Working tree".to_owned());
        let pair = Pair {
            left: Source::from_bytes(&png_bytes(4, 3, None)).unwrap(),
            right: Source::from_bytes(&png_bytes(4, 3, Some((1, 2)))).unwrap(),
        };
        let Tab::Image(mut viewer) = comparison_tab("logo.png".into(), "logo.png".into(), pair.clone(), labels.clone(), &ctx) else {
            panic!("expected an image comparison");
        };
        wait(&mut viewer, &ctx);
        let compare = viewer.compare.as_ref().unwrap();
        assert_eq!(compare.difference.as_ref().map(|(_, changed)| *changed), Some(1));
        assert_eq!(viewer.side_label(0), format!("Index · 4 × 3 · {}", human_size(pair.left.size)));
        for mode in Mode::ALL {
            viewer.compare.as_mut().unwrap().mode = mode;
            frame(
                &ctx,
                &mut viewer,
                vec![egui::Event::PointerMoved(pos2(100.0, 150.0)), egui::Event::Zoom(1.5)],
            );
        }

        // Added: no old side; still pictures.
        let added = Pair {
            left: Source::empty(),
            right: pair.right.clone(),
        };
        let Tab::Image(mut viewer) = comparison_tab("logo.png".into(), "logo.png".into(), added, labels.clone(), &ctx) else {
            panic!("expected an image comparison");
        };
        wait(&mut viewer, &ctx);
        assert!(viewer.sides[0].picture.is_none() && viewer.sides[1].picture.is_some());
        assert!(viewer.side_label(0).ends_with("none"));
        frame(&ctx, &mut viewer, Vec::new());

        // Not an image (by name or by content): the hex comparison.
        assert!(matches!(
            comparison_tab("data.bin".into(), String::new(), pair, labels.clone(), &ctx),
            Tab::Hex(_)
        ));
        let garbage = Pair {
            left: Source::from_bytes(b"\x00\x01garbage").unwrap(),
            right: Source::empty(),
        };
        assert!(matches!(
            comparison_tab("logo.png".into(), String::new(), garbage, labels, &ctx),
            Tab::Hex(_)
        ));
    }

    #[test]
    fn a_changed_png_in_git_opens_as_a_picture_comparison() {
        let root = temp("git");
        let run = |args: &[&str]| git::run(&root, args).unwrap();
        run(&["init"]);
        run(&["config", "user.email", "edittr@example.com"]);
        run(&["config", "user.name", "Edittr"]);
        let file = root.join("logo.png");
        std::fs::write(&file, png_bytes(5, 5, None)).unwrap();
        run(&["add", "."]);
        run(&["commit", "-m", "Logo"]);
        std::fs::write(&file, png_bytes(5, 5, Some((4, 4)))).unwrap();
        let change = FileChange {
            path: "logo.png".into(),
            code: 'M',
        };
        let ctx = egui::Context::default();
        let Ok((Tab::Image(mut viewer), _)) = hex_view::vcs_comparison(file, "logo.png".into(), Vcs::Git, &root, &change, false, &ctx)
        else {
            panic!("expected an image comparison");
        };
        wait(&mut viewer, &ctx);
        assert_eq!(
            viewer.compare.as_ref().unwrap().labels,
            ("Index".to_owned(), "Working tree".to_owned())
        );
        assert_eq!(viewer.compare.as_ref().unwrap().difference.as_ref().map(|(_, n)| *n), Some(1));
        drop(viewer);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn difference_marks_changed_and_out_of_bounds_pixels() {
        let old = RgbaImage::from_pixel(2, 2, image::Rgba([10, 10, 10, 255]));
        let mut new = RgbaImage::from_pixel(3, 2, image::Rgba([10, 10, 10, 255]));
        new.put_pixel(0, 0, image::Rgba([10, 10, 11, 255]));
        let (image, changed) = difference(&old, &new);
        assert_eq!(image.dimensions(), (3, 2));
        assert_eq!(changed, 3, "one changed pixel and a new column of two");
        assert_eq!(image.get_pixel(0, 0).0, CHANGED);
        assert_ne!(image.get_pixel(1, 1).0, CHANGED);
    }

    #[test]
    fn human_sizes() {
        assert_eq!(human_size(12), "12 bytes");
        assert_eq!(human_size(2048), "2.0 KB");
        assert_eq!(human_size(3 * 1024 * 1024), "3.0 MB");
    }
}
