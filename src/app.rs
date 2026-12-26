use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use egui::{
    Align, Color32, CornerRadius, CursorIcon, Frame, Key, Margin, Modifiers, Order, Pos2, Rect,
    Sense, Shape, Stroke, TextureId, Ui, Vec2, ViewportCommand, pos2, vec2,
};
use fastframe_file::{Access, Writer};
use fastframe_scroll::Scrolling;
use fastframe_ui::{
    Button, ButtonRole, Input, Label, Look, Separator, TextRole, Tooltip, TooltipPlacement,
    button_styles, tokens,
};

use crate::annotations::{
    AnnotationStore, NormPoint, Stroke as InkStroke, StrokeKind, sidecar_path, smooth_points,
};
use crate::icons::Icon;
use crate::pdf_engine::{
    PageMeta, PageTextureCache, PdfWorker, SearchHit, WorkerEvent, quantize_width_px,
};

const HEADER_HEIGHT: f32 = 40.0;

const PALETTE: &[(Color32, &str)] = &[
    (Color32::from_rgb(239, 68, 68), "Red"),
    (Color32::from_rgb(59, 130, 246), "Blue"),
    (Color32::from_rgb(245, 158, 11), "Yellow"),
    (Color32::from_rgb(24, 24, 27), "Ink"),
];

const PEN_WIDTH_REL: f32 = 0.0030;
const HIGHLIGHTER_WIDTH_REL: f32 = 0.020;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ViewMode {
    Single,
    Continuous,
    Grid,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tool {
    Hand,
    Pen,
    Highlighter,
    Eraser,
}

struct ActiveDrawing {
    page: usize,
    stroke: InkStroke,
}

struct Toast {
    text: String,
    is_error: bool,
    expires_at: Instant,
}

pub struct FastPdfApp {
    worker: PdfWorker,
    file_writer: Writer,
    scrolling: Scrolling,
    dark_mode: bool,

    doc_id: u64,
    pdf_path: Option<PathBuf>,
    pdf_title: String,
    pages: Vec<PageMeta>,
    cache: PageTextureCache,

    view_mode: ViewMode,
    current_page: usize,
    pending_scroll_to_page: Option<usize>,
    page_jump_buf: String,
    page_jump_focused: bool,

    zoom: f32,
    zoom_target: f32,
    pan_offset: Vec2,
    fit_mode: bool,
    last_viewport_size: Vec2,

    hud_hidden: bool,

    tool: Tool,
    pen_color_idx: usize,
    highlighter_color_idx: usize,
    active_drawing: Option<ActiveDrawing>,
    annotations: AnnotationStore,
    last_edit_at: Option<Instant>,

    show_search: bool,
    focus_search_next: bool,
    search_query: String,
    last_searched_query: String,
    search_hits: Vec<SearchHit>,
    active_hit_idx: usize,

    toast: Option<Toast>,
    fatal_error: Option<String>,
    state_dir: Option<PathBuf>,
}

impl FastPdfApp {
    pub fn new(cc: &eframe::CreationContext<'_>, initial_pdf: Option<PathBuf>) -> Self {
        fastframe_file::mark_ui_thread();
        egui_extras::install_image_loaders(&cc.egui_ctx);
        fastframe_icons::install::<Icon>(&cc.egui_ctx);
        fastframe_titlebar::install(&cc.egui_ctx);

        let mut fonts = fastframe_fonts::FontSetup::default().definitions();
        let rendering = fastframe_text::detect();
        rendering.apply_to(&mut fonts);
        cc.egui_ctx.set_fonts(fonts);

        fastframe_ui::set_look(&cc.egui_ctx, Look::studio().egui_visuals(true));
        cc.egui_ctx.set_theme(egui::Theme::Dark);
        cc.egui_ctx
            .all_styles_mut(|style| rendering.apply_to_visuals(&mut style.visuals));

        let state_dir =
            fastframe_dirs::Dirs::platform("com", "fastpdf", "fastpdf").map(|d| d.state);

        let worker = PdfWorker::spawn(cc.egui_ctx.clone());
        let mut app = Self {
            worker,
            file_writer: Writer::new(),
            scrolling: Scrolling::default(),
            dark_mode: true,

            doc_id: 0,
            pdf_path: None,
            pdf_title: String::new(),
            pages: Vec::new(),
            cache: PageTextureCache::default(),

            view_mode: ViewMode::Single,
            current_page: 0,
            pending_scroll_to_page: None,
            page_jump_buf: String::from("1"),
            page_jump_focused: false,

            zoom: 1.0,
            zoom_target: 1.0,
            pan_offset: Vec2::ZERO,
            fit_mode: true,
            last_viewport_size: Vec2::ZERO,

            hud_hidden: false,

            tool: Tool::Hand,
            pen_color_idx: 0,
            highlighter_color_idx: 2,
            active_drawing: None,
            annotations: AnnotationStore::default(),
            last_edit_at: None,

            show_search: false,
            focus_search_next: false,
            search_query: String::new(),
            last_searched_query: String::new(),
            search_hits: Vec::new(),
            active_hit_idx: 0,

            toast: None,
            fatal_error: None,
            state_dir,
        };

        let target = initial_pdf.or_else(|| app.load_last_opened_path());
        if let Some(path) = target.filter(|p| p.exists()) {
            app.open_pdf(path);
        }

        app
    }

    fn load_last_opened_path(&self) -> Option<PathBuf> {
        let dir = self.state_dir.as_ref()?;
        let text = std::fs::read_to_string(dir.join("last_opened.txt")).ok()?;
        let trimmed = text.trim();
        (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
    }

    fn save_last_opened_path(&self, path: &Path) {
        if let Some(dir) = &self.state_dir {
            let content = path.to_string_lossy().into_owned().into_bytes();
            self.file_writer
                .write(&dir.join("last_opened.txt"), content, Access::Default);
        }
    }

    fn open_pdf(&mut self, path: PathBuf) {
        self.flush_annotations_if_dirty();
        self.doc_id = self.doc_id.wrapping_add(1).max(1);
        self.pdf_path = Some(path.clone());
        self.pdf_title = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("Document.pdf")
            .to_owned();
        self.pages.clear();
        self.cache.clear();
        self.active_drawing = None;
        self.search_hits.clear();
        self.last_searched_query.clear();

        match AnnotationStore::load_for_pdf(&path) {
            Ok(store) => self.annotations = store,
            Err(err) => {
                self.annotations = AnnotationStore::default();
                self.set_toast(err, true);
            }
        }

        self.current_page = self.annotations.doc.last_page;
        self.page_jump_buf = format!("{}", self.current_page + 1);
        self.fit_mode = true;
        self.zoom = 1.0;
        self.zoom_target = 1.0;
        self.pan_offset = Vec2::ZERO;

        self.save_last_opened_path(&path);
        self.worker.open(self.doc_id, path);
    }

    fn set_toast(&mut self, text: impl Into<String>, is_error: bool) {
        self.toast = Some(Toast {
            text: text.into(),
            is_error,
            expires_at: Instant::now() + Duration::from_secs(if is_error { 5 } else { 3 }),
        });
    }

    fn flush_annotations_if_dirty(&mut self) {
        if !self.annotations.dirty {
            return;
        }
        let Some(pdf_path) = &self.pdf_path else {
            return;
        };
        self.annotations.doc.last_page = self.current_page;
        match self.annotations.to_json_bytes() {
            Ok(bytes) => {
                self.file_writer
                    .write(&sidecar_path(pdf_path), bytes, Access::Default);
                self.annotations.dirty = false;
                self.last_edit_at = None;
            }
            Err(err) => self.set_toast(err, true),
        }
    }

    fn maybe_autosave(&mut self) {
        if self.annotations.dirty
            && let Some(t) = self.last_edit_at
            && t.elapsed() >= Duration::from_millis(450)
        {
            self.flush_annotations_if_dirty();
        }
    }

    fn is_fullscreen(ctx: &egui::Context) -> bool {
        ctx.input(|i| i.viewport().fullscreen.unwrap_or(false))
    }

    fn toggle_fullscreen(&mut self, ctx: &egui::Context) {
        let next = !Self::is_fullscreen(ctx);
        ctx.send_viewport_cmd(ViewportCommand::Fullscreen(next));
        ctx.request_repaint();
    }

    fn toggle_theme(&mut self, ctx: &egui::Context) {
        self.dark_mode = !self.dark_mode;
        ctx.set_theme(if self.dark_mode {
            egui::Theme::Dark
        } else {
            egui::Theme::Light
        });
        let rendering = fastframe_text::detect();
        ctx.all_styles_mut(|style| rendering.apply_to_visuals(&mut style.visuals));
    }

    fn reset_zoom(&mut self) {
        self.fit_mode = true;
        self.zoom_target = 1.0;
        self.pan_offset = Vec2::ZERO;
    }

    fn tick_smooth_zoom(&mut self, ctx: &egui::Context) {
        let target = if self.fit_mode { 1.0 } else { self.zoom_target };
        let diff = target - self.zoom;
        if diff.abs() > 0.002 {
            self.zoom += diff * 0.28;
            ctx.request_repaint();
        } else {
            self.zoom = target;
        }
    }

    fn go_to_page(&mut self, page: usize) {
        if self.pages.is_empty() {
            return;
        }
        let target = page.min(self.pages.len() - 1);
        if target != self.current_page {
            self.current_page = target;
            self.annotations.doc.last_page = target;
            self.annotations.dirty = true;
            if self.last_edit_at.is_none() {
                self.last_edit_at = Some(Instant::now());
            }
        }
        if !self.page_jump_focused {
            self.page_jump_buf = format!("{}", target + 1);
        }
        if self.view_mode == ViewMode::Continuous {
            self.pending_scroll_to_page = Some(target);
        } else if self.view_mode == ViewMode::Grid {
            self.view_mode = ViewMode::Single;
        }
    }

    fn pick_and_open_pdf(&mut self) {
        if let Some(path) = rfd::FileDialog::new()
            .add_filter("PDF Documents", &["pdf"])
            .pick_file()
        {
            self.open_pdf(path);
        }
    }

    fn export_pdf(&mut self) {
        let Some(src) = self.pdf_path.clone() else {
            return;
        };
        let stem = src
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("document");
        let mut dialog = rfd::FileDialog::new()
            .add_filter("PDF Documents", &["pdf"])
            .set_file_name(format!("{stem}_annotated.pdf"));
        if let Some(parent) = src.parent() {
            dialog = dialog.set_directory(parent);
        }
        if let Some(dst) = dialog.save_file() {
            self.flush_annotations_if_dirty();
            self.worker.export(src, dst, self.annotations.doc.clone());
            self.set_toast("Exporting annotated PDF...", false);
        }
    }

    fn process_worker_events(&mut self, ctx: &egui::Context) {
        for ev in self.worker.drain_events() {
            match ev {
                WorkerEvent::Opened {
                    doc_id,
                    path,
                    pages,
                } => {
                    if doc_id != self.doc_id {
                        continue;
                    }
                    let title = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("fastpdf");
                    ctx.send_viewport_cmd(ViewportCommand::Title(format!("{title} — fastpdf")));
                    self.pdf_path = Some(path);
                    self.pages = pages;
                    if !self.pages.is_empty() {
                        self.current_page = self.current_page.min(self.pages.len() - 1);
                        self.page_jump_buf = format!("{}", self.current_page + 1);
                    }
                }
                WorkerEvent::OpenFailed { error } => {
                    self.set_toast(error, true);
                }
                WorkerEvent::Rendered {
                    doc_id,
                    page,
                    width_bucket,
                    is_thumb,
                    image,
                } => {
                    if doc_id != self.doc_id {
                        continue;
                    }
                    self.cache
                        .insert_rendered(ctx, page, width_bucket, is_thumb, image);
                }
                WorkerEvent::SearchResults {
                    doc_id,
                    query,
                    hits,
                } => {
                    if doc_id != self.doc_id || query != self.search_query {
                        continue;
                    }
                    self.search_hits = hits;
                    self.active_hit_idx = 0;
                    if let Some(first) = self.search_hits.first() {
                        self.go_to_page(first.page);
                    }
                }
                WorkerEvent::ExportDone {
                    dst,
                    annotated_pages,
                } => {
                    let name = dst
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("exported.pdf");
                    self.set_toast(
                        format!("Exported {name} ({annotated_pages} annotated pages)"),
                        false,
                    );
                }
                WorkerEvent::ExportFailed { error } => {
                    self.set_toast(error, true);
                }
                WorkerEvent::FatalError(err) => {
                    self.fatal_error = Some(err);
                }
            }
        }
    }

    fn handle_dropped_files(&mut self, ctx: &egui::Context) {
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .filter(|p| {
                    p.extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
                })
                .collect()
        });
        if let Some(path) = dropped.into_iter().next() {
            self.open_pdf(path);
        }
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        let wants_keyboard = ctx.egui_wants_keyboard_input();

        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::O)) {
            self.pick_and_open_pdf();
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::E)) {
            self.export_pdf();
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::F)) {
            self.show_search = true;
            self.focus_search_next = true;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::Z))
            && let Some(page) = self.annotations.undo()
        {
            self.last_edit_at = Some(Instant::now());
            self.go_to_page(page);
        }
        if (ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::Y))
            || ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::Z)))
            && let Some(page) = self.annotations.redo()
        {
            self.last_edit_at = Some(Instant::now());
            self.go_to_page(page);
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::Delete))
            && self.annotations.clear_page(self.current_page)
        {
            self.last_edit_at = Some(Instant::now());
        }
        if ctx.input_mut(|i| {
            i.consume_key(Modifiers::COMMAND, Key::Plus)
                || i.consume_key(Modifiers::COMMAND, Key::Equals)
        }) {
            self.fit_mode = false;
            self.zoom_target = (self.zoom_target * 1.15).clamp(0.25, 5.0);
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::Minus)) {
            self.fit_mode = false;
            self.zoom_target = (self.zoom_target / 1.15).clamp(0.25, 5.0);
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::Num0)) {
            self.reset_zoom();
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F11)) {
            self.toggle_fullscreen(ctx);
        }

        if wants_keyboard {
            if self.show_search && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
                self.show_search = false;
            }
            return;
        }

        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            if self.show_search {
                self.show_search = false;
            } else if self.hud_hidden {
                self.hud_hidden = false;
            } else if Self::is_fullscreen(ctx) {
                self.toggle_fullscreen(ctx);
            } else if self.view_mode == ViewMode::Grid {
                self.view_mode = ViewMode::Single;
            } else if self.tool != Tool::Hand {
                self.tool = Tool::Hand;
            }
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Tab)) {
            self.hud_hidden = !self.hud_hidden;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::ALT, Key::T)) {
            self.toggle_theme(ctx);
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::V)) {
            self.tool = Tool::Hand;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::P)) {
            self.tool = Tool::Pen;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::H)) {
            self.tool = Tool::Highlighter;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::E)) {
            self.tool = Tool::Eraser;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::G)) {
            self.view_mode = if self.view_mode == ViewMode::Grid {
                ViewMode::Single
            } else {
                ViewMode::Grid
            };
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Num1)) {
            self.view_mode = ViewMode::Single;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Num2)) {
            self.view_mode = ViewMode::Continuous;
            self.pending_scroll_to_page = Some(self.current_page);
        }

        if self.view_mode != ViewMode::Grid && !self.pages.is_empty() {
            let next = ctx.input_mut(|i| {
                i.consume_key(Modifiers::NONE, Key::ArrowRight)
                    || i.consume_key(Modifiers::NONE, Key::PageDown)
                    || i.consume_key(Modifiers::NONE, Key::Space)
            });
            let prev = ctx.input_mut(|i| {
                i.consume_key(Modifiers::NONE, Key::ArrowLeft)
                    || i.consume_key(Modifiers::NONE, Key::PageUp)
                    || i.consume_key(Modifiers::SHIFT, Key::Space)
            });
            let home = ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Home));
            let end = ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::End));

            if next && self.current_page + 1 < self.pages.len() {
                self.go_to_page(self.current_page + 1);
            } else if prev && self.current_page > 0 {
                self.go_to_page(self.current_page - 1);
            } else if home {
                self.go_to_page(0);
            } else if end {
                self.go_to_page(self.pages.len() - 1);
            }
        }
    }

    fn show_titlebar(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        if !fastframe_titlebar::visible(&ctx) {
            return;
        }
        let t = tokens(&ctx);
        let footprint = fastframe_titlebar::footprint(&ctx, HEADER_HEIGHT);
        let has_doc = !self.pages.is_empty();

        egui::Panel::top("fastpdf-titlebar")
            .exact_size(HEADER_HEIGHT)
            .frame(
                Frame::new()
                    .fill(t.bars.title)
                    .inner_margin(Margin::ZERO)
                    .stroke(Stroke::new(1.0, t.bars.title_border)),
            )
            .show(ui, |ui| {
                let header_rect = ui.max_rect();
                fastframe_titlebar::drag(ui, header_rect);

                // Left: brand mark + open button + clean document title
                let left_rect = Rect::from_min_max(
                    pos2(header_rect.left() + footprint.left + 12.0, header_rect.top()),
                    pos2(
                        (header_rect.center().x - 160.0).max(header_rect.left() + 180.0),
                        header_rect.bottom(),
                    ),
                );
                ui.scope_builder(egui::UiBuilder::new().max_rect(left_rect), |ui| {
                    ui.horizontal_centered(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        let (dot_rect, _) = ui.allocate_exact_size(vec2(8.0, 8.0), Sense::hover());
                        ui.painter()
                            .circle_filled(dot_rect.center(), 4.0, t.primary.background);

                        let title_text = if has_doc {
                            self.pdf_title.as_str()
                        } else {
                            "fastpdf"
                        };
                        ui.add(
                            Label::new(title_text)
                                .font(TextRole::Headline)
                                .color(t.foreground)
                                .max_lines(1),
                        );

                        let open_btn = ui.add(
                            Button::icon_only(Icon::Open.image(t.muted_foreground, 14.0))
                                .style(&button_styles::Ghost)
                                .small(),
                        );
                        if open_btn.clicked() {
                            self.pick_and_open_pdf();
                        }
                        Tooltip::new("Open PDF")
                            .shortcut("Ctrl+O")
                            .placement(TooltipPlacement::Bottom)
                            .show(open_btn);
                    });
                });

                // Center: sleek compact tool capsule inside the header
                if has_doc {
                    egui::Area::new(egui::Id::unique("fastpdf-header-tools"))
                        .order(Order::Foreground)
                        .anchor(egui::Align2::CENTER_TOP, vec2(0.0, 5.0))
                        .show(&ctx, |ui| {
                            self.show_compact_tool_strip(ui, false);
                        });
                }
            });

        let style = fastframe_titlebar::Style {
            icon: t.muted_foreground,
            button: t.secondary.background,
            header_height: HEADER_HEIGHT,
        };
        fastframe_titlebar::controls(ui, &style, &fastframe_titlebar::Labels::default());
        fastframe_titlebar::resize(ui);
    }

    fn show_fullscreen_hud(&mut self, ctx: &egui::Context) {
        if !Self::is_fullscreen(ctx) || self.hud_hidden || self.pages.is_empty() {
            return;
        }
        let t = tokens(ctx);
        egui::Area::new(egui::Id::unique("fastpdf-fs-pill"))
            .order(Order::Foreground)
            .anchor(egui::Align2::CENTER_TOP, vec2(0.0, 10.0))
            .show(ctx, |ui| {
                Frame::new()
                    .fill(t.popover.gamma_multiply(0.92))
                    .corner_radius(CornerRadius::same(99))
                    .stroke(Stroke::new(1.0, t.border))
                    .inner_margin(Margin::symmetric(8, 4))
                    .show(ui, |ui| {
                        self.show_compact_tool_strip(ui, true);
                    });
            });
    }

    fn show_compact_tool_strip(&mut self, ui: &mut Ui, show_open: bool) {
        let ctx = ui.ctx().clone();
        let t = tokens(&ctx);
        let fg = t.foreground;
        let muted = t.muted_foreground;
        let is_fs = Self::is_fullscreen(&ctx);

        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 2.0;

            if show_open {
                let open_btn = ui.add(
                    Button::icon_only(Icon::Open.image(fg, 15.0))
                        .style(&button_styles::Ghost)
                        .small(),
                );
                if open_btn.clicked() {
                    self.pick_and_open_pdf();
                }
                Tooltip::new("Open PDF")
                    .shortcut("Ctrl+O")
                    .placement(TooltipPlacement::Bottom)
                    .show(open_btn);
                ui.add(Separator::vertical().length(14.0));
            }

            self.tool_button(ui, Tool::Hand, Icon::Hand, "Pan", "V");
            self.tool_button(ui, Tool::Pen, Icon::Pen, "Pen", "P");
            self.tool_button(ui, Tool::Highlighter, Icon::Highlighter, "Highlight", "H");
            self.tool_button(ui, Tool::Eraser, Icon::Eraser, "Eraser", "E");

            if matches!(self.tool, Tool::Pen | Tool::Highlighter) {
                ui.add_space(4.0);
                self.show_color_swatches(ui);
            }

            if self.annotations.can_undo() {
                ui.add(Separator::vertical().length(14.0));
                let undo_btn = ui.add(
                    Button::icon_only(Icon::Undo.image(fg, 14.0))
                        .style(&button_styles::Ghost)
                        .small(),
                );
                if undo_btn.clicked()
                    && let Some(p) = self.annotations.undo()
                {
                    self.last_edit_at = Some(Instant::now());
                    self.go_to_page(p);
                }
                Tooltip::new("Undo")
                    .shortcut("Ctrl+Z")
                    .placement(TooltipPlacement::Bottom)
                    .show(undo_btn);
            }

            ui.add(Separator::vertical().length(14.0));

            let grid_active = self.view_mode == ViewMode::Grid;
            let grid_btn = ui.add(if grid_active {
                Button::icon_only(Icon::Grid.image(t.primary.foreground, 14.0))
                    .role(ButtonRole::Primary)
                    .small()
            } else {
                Button::icon_only(Icon::Grid.image(fg, 14.0))
                    .style(&button_styles::Ghost)
                    .small()
            });
            if grid_btn.clicked() {
                self.view_mode = if grid_active {
                    ViewMode::Single
                } else {
                    ViewMode::Grid
                };
            }
            Tooltip::new("All slides")
                .shortcut("G")
                .placement(TooltipPlacement::Bottom)
                .show(grid_btn);

            let export_btn = ui.add(
                Button::icon_only(
                    Icon::Export.image(
                        if self.annotations.total_stroke_count() > 0 {
                            fg
                        } else {
                            muted
                        },
                        14.0,
                    ),
                )
                .style(&button_styles::Ghost)
                .small(),
            );
            if export_btn.clicked() {
                self.export_pdf();
            }
            Tooltip::new("Export PDF")
                .shortcut("Ctrl+E")
                .placement(TooltipPlacement::Bottom)
                .show(export_btn);

            let fs_icon = if is_fs {
                Icon::ExitFullscreen
            } else {
                Icon::Fullscreen
            };
            let fs_btn = ui.add(
                Button::icon_only(fs_icon.image(if is_fs { t.primary.background } else { fg }, 14.0))
                    .style(&button_styles::Ghost)
                    .small(),
            );
            if fs_btn.clicked() {
                self.toggle_fullscreen(&ctx);
            }
            Tooltip::new(if is_fs { "Exit fullscreen" } else { "Fullscreen" })
                .shortcut("F11")
                .placement(TooltipPlacement::Bottom)
                .show(fs_btn);
        });
    }

    fn tool_button(&mut self, ui: &mut Ui, tool: Tool, icon: Icon, label: &str, shortcut: &str) {
        let t = tokens(ui.ctx());
        let active = self.tool == tool;
        let tint = if active {
            t.primary.foreground
        } else {
            t.foreground
        };
        let mut btn = Button::icon_only(icon.image(tint, 14.0)).small();
        if active {
            btn = btn.role(ButtonRole::Primary);
        } else {
            btn = btn.style(&button_styles::Ghost);
        }
        let resp = ui.add(btn);
        if resp.clicked() {
            self.tool = tool;
        }
        Tooltip::new(label)
            .shortcut(shortcut)
            .placement(TooltipPlacement::Bottom)
            .show(resp);
    }

    fn active_color_idx(&self) -> usize {
        match self.tool {
            Tool::Highlighter => self.highlighter_color_idx,
            _ => self.pen_color_idx,
        }
    }

    fn set_active_color_idx(&mut self, idx: usize) {
        match self.tool {
            Tool::Highlighter => self.highlighter_color_idx = idx,
            _ => self.pen_color_idx = idx,
        }
    }

    fn show_color_swatches(&mut self, ui: &mut Ui) {
        let t = tokens(ui.ctx());
        let active_idx = self.active_color_idx();
        for (idx, &(color, name)) in PALETTE.iter().enumerate() {
            let (rect, resp) = ui.allocate_exact_size(vec2(16.0, 16.0), Sense::click());
            let selected = active_idx == idx;
            let radius = if selected { 6.0 } else { 4.8 };
            let center = rect.center();
            if selected || resp.hovered() {
                ui.painter().circle_stroke(
                    center,
                    7.5,
                    Stroke::new(
                        1.5,
                        if selected {
                            t.foreground
                        } else {
                            t.muted_foreground
                        },
                    ),
                );
            }
            ui.painter().circle_filled(center, radius, color);
            if resp.clicked() {
                self.set_active_color_idx(idx);
            }
            Tooltip::new(name)
                .placement(TooltipPlacement::Bottom)
                .show(resp);
        }
    }

    fn show_bottom_scrubber_pill(&mut self, ctx: &egui::Context) {
        if self.hud_hidden || self.pages.is_empty() {
            return;
        }
        let t = tokens(ctx);
        let page_count = self.pages.len();
        let screen = ctx.content_rect();
        let pill_w = (screen.width() * 0.58).clamp(300.0, 720.0);
        let mut jump_to = None;

        egui::Area::new(egui::Id::unique("fastpdf-scrubber-pill"))
            .order(Order::Foreground)
            .anchor(egui::Align2::CENTER_BOTTOM, vec2(0.0, -10.0))
            .show(ctx, |ui| {
                Frame::new()
                    .fill(t.popover.gamma_multiply(0.92))
                    .corner_radius(CornerRadius::same(99))
                    .stroke(Stroke::new(1.0, t.border))
                    .inner_margin(Margin::symmetric(14, 5))
                    .show(ui, |ui| {
                        ui.set_width(pill_w);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;

                            let track_w = (pill_w - 110.0).max(140.0);
                            let (track_hit_rect, resp) =
                                ui.allocate_exact_size(vec2(track_w, 20.0), Sense::click_and_drag());
                            let bar_rect = Rect::from_center_size(
                                track_hit_rect.center(),
                                vec2((track_w - 8.0).max(40.0), 5.0),
                            );

                            ui.painter().rect_filled(
                                bar_rect,
                                CornerRadius::same(3),
                                t.controls.slider_bar,
                            );

                            let frac = if page_count <= 1 {
                                0.0
                            } else {
                                self.current_page as f32 / (page_count - 1) as f32
                            };
                            let fill_rect = Rect::from_min_max(
                                bar_rect.min,
                                pos2(bar_rect.left() + bar_rect.width() * frac, bar_rect.bottom()),
                            );
                            ui.painter().rect_filled(
                                fill_rect,
                                CornerRadius::same(3),
                                t.primary.background,
                            );

                            if page_count > 1 {
                                for &annotated_page in self.annotations.doc.pages.keys() {
                                    if self.annotations.has_annotations(annotated_page) {
                                        let p_frac =
                                            annotated_page as f32 / (page_count - 1) as f32;
                                        let tx = bar_rect.left() + bar_rect.width() * p_frac;
                                        ui.painter().line_segment(
                                            [
                                                pos2(tx, bar_rect.top() - 2.5),
                                                pos2(tx, bar_rect.bottom() + 2.5),
                                            ],
                                            Stroke::new(2.0, Color32::from_rgb(245, 158, 11)),
                                        );
                                    }
                                }
                            }

                            let thumb_x = bar_rect.left() + bar_rect.width() * frac;
                            let hovered_or_dragged = resp.hovered() || resp.dragged();
                            if hovered_or_dragged {
                                ui.painter().circle_filled(
                                    pos2(thumb_x, bar_rect.center().y),
                                    11.0,
                                    t.primary.background.gamma_multiply(0.22),
                                );
                            }
                            let thumb_r = if hovered_or_dragged { 6.5 } else { 5.0 };
                            ui.painter().circle_filled(
                                pos2(thumb_x, bar_rect.center().y),
                                thumb_r,
                                t.primary.foreground,
                            );
                            ui.painter().circle_stroke(
                                pos2(thumb_x, bar_rect.center().y),
                                thumb_r,
                                Stroke::new(1.8, t.primary.background),
                            );

                            if let Some(pointer_pos) = resp.interact_pointer_pos() {
                                let t_val = ((pointer_pos.x - bar_rect.left()) / bar_rect.width())
                                    .clamp(0.0, 1.0);
                                let target_page = ((t_val * (page_count - 1) as f32).round()
                                    as usize)
                                    .min(page_count - 1);
                                if resp.clicked() || resp.dragged() {
                                    jump_to = Some(target_page);
                                }
                            }

                            if let Some(hover_pos) =
                                resp.hover_pos().filter(|_| hovered_or_dragged)
                            {
                                let t_val = ((hover_pos.x - bar_rect.left()) / bar_rect.width())
                                    .clamp(0.0, 1.0);
                                let preview_page = ((t_val * (page_count - 1) as f32).round()
                                    as usize)
                                    .min(page_count - 1);
                                self.show_scrubber_preview(
                                    ctx,
                                    preview_page,
                                    hover_pos.x,
                                    track_hit_rect.top(),
                                );
                            }

                            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                                ui.add(
                                    Label::new(format!("/ {page_count}"))
                                        .font(TextRole::Caption)
                                        .color(t.muted_foreground),
                                );
                                let input_resp = Input::new(&mut self.page_jump_buf)
                                    .width(44.0)
                                    .small()
                                    .show(ui);
                                self.page_jump_focused = input_resp.response.has_focus();
                                if input_resp.submitted {
                                    if let Ok(one_based) = self.page_jump_buf.trim().parse::<usize>()
                                        && one_based >= 1
                                        && one_based <= page_count
                                    {
                                        jump_to = Some(one_based - 1);
                                    }
                                    self.page_jump_buf = format!("{}", self.current_page + 1);
                                }
                            });
                        });
                    });
            });

        if let Some(p) = jump_to {
            self.go_to_page(p);
        }
    }

    fn show_scrubber_preview(
        &mut self,
        ctx: &egui::Context,
        preview_page: usize,
        cursor_x: f32,
        bar_top: f32,
    ) {
        let meta = self.pages[preview_page];
        let preview_w = 224.0;
        let preview_h = (preview_w * meta.aspect()).clamp(90.0, 260.0);
        let card_size = vec2(preview_w + 12.0, preview_h + 28.0);
        let screen = ctx.content_rect();
        let x = (cursor_x - card_size.x * 0.5)
            .clamp(screen.left() + 8.0, screen.right() - card_size.x - 8.0);
        let y = (bar_top - card_size.y - 12.0).max(screen.top() + 8.0);

        self.cache.ensure_thumb(&self.worker, self.doc_id, preview_page);
        let t = tokens(ctx);

        egui::Area::new(egui::Id::unique("fastpdf-scrub-preview"))
            .order(Order::Tooltip)
            .fixed_pos(pos2(x, y))
            .interactable(false)
            .show(ctx, |ui| {
                Frame::new()
                    .fill(t.popover)
                    .corner_radius(CornerRadius::same(10))
                    .stroke(Stroke::new(1.0, t.border))
                    .inner_margin(Margin::same(6))
                    .show(ui, |ui| {
                        let img_rect = ui
                            .allocate_exact_size(vec2(preview_w, preview_h), Sense::hover())
                            .0;
                        if let Some(tex) = self.cache.thumbnail(preview_page) {
                            paint_texture_fit(
                                ui.painter(),
                                tex.id(),
                                img_rect,
                                CornerRadius::same(5),
                            );
                        } else {
                            ui.painter()
                                .rect_filled(img_rect, CornerRadius::same(5), t.muted);
                        }
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            ui.add(
                                Label::new(format!("Slide {}", preview_page + 1))
                                    .font(TextRole::Headline)
                                    .color(t.foreground),
                            );
                            if self.annotations.has_annotations(preview_page) {
                                ui.add(
                                    Label::new("• Annotated")
                                        .font(TextRole::Caption)
                                        .color(Color32::from_rgb(245, 158, 11)),
                                );
                            }
                        });
                    });
            });
    }

    fn show_search_overlay(&mut self, ctx: &egui::Context) {
        if !self.show_search || self.pages.is_empty() {
            return;
        }
        let t = tokens(ctx);
        let screen = ctx.content_rect();
        let top_y = if fastframe_titlebar::visible(ctx) {
            HEADER_HEIGHT + 10.0
        } else {
            12.0
        };
        let mut jump_to = None;
        let mut close_search = false;

        egui::Area::new(egui::Id::unique("fastpdf-search-box"))
            .order(Order::Foreground)
            .fixed_pos(pos2(
                (screen.right() - 336.0).max(screen.left() + 12.0),
                top_y,
            ))
            .show(ctx, |ui| {
                Frame::new()
                    .fill(t.popover)
                    .corner_radius(CornerRadius::same(10))
                    .stroke(Stroke::new(1.0, t.border))
                    .inner_margin(Margin::same(10))
                    .show(ui, |ui| {
                        ui.set_width(316.0);
                        ui.horizontal(|ui| {
                            let input_resp = Input::search(&mut self.search_query)
                                .placeholder("Find in slides...")
                                .width(210.0)
                                .small()
                                .show(ui);
                            if self.focus_search_next {
                                input_resp.response.request_focus();
                                self.focus_search_next = false;
                            }
                            if self.search_query != self.last_searched_query {
                                self.last_searched_query = self.search_query.clone();
                                self.worker.search(self.doc_id, self.search_query.clone());
                            }
                            if input_resp.submitted && !self.search_hits.is_empty() {
                                self.active_hit_idx =
                                    (self.active_hit_idx + 1) % self.search_hits.len();
                                jump_to = Some(self.search_hits[self.active_hit_idx].page);
                            }

                            if !self.search_hits.is_empty() {
                                ui.add(
                                    Label::new(format!(
                                        "{}/{}",
                                        self.active_hit_idx + 1,
                                        self.search_hits.len()
                                    ))
                                    .font(TextRole::Caption)
                                    .color(t.muted_foreground),
                                );
                            }

                            let close_btn = ui.add(
                                Button::icon_only(Icon::Close.image(t.muted_foreground, 14.0))
                                    .style(&button_styles::Ghost)
                                    .small(),
                            );
                            if close_btn.clicked() {
                                close_search = true;
                            }
                        });

                        if !self.search_hits.is_empty() {
                            ui.add_space(6.0);
                            egui::ScrollArea::vertical()
                                .max_height(220.0)
                                .show(ui, |ui| {
                                    for (idx, hit) in self.search_hits.iter().enumerate() {
                                        let active = idx == self.active_hit_idx;
                                        let (row_rect, resp) = ui.allocate_exact_size(
                                            vec2(ui.available_width(), 38.0),
                                            Sense::click(),
                                        );
                                        if active || resp.hovered() {
                                            ui.painter().rect_filled(
                                                row_rect,
                                                CornerRadius::same(5),
                                                if active {
                                                    t.secondary.background
                                                } else {
                                                    t.muted
                                                },
                                            );
                                        }
                                        ui.painter().text(
                                            pos2(row_rect.left() + 6.0, row_rect.top() + 4.0),
                                            egui::Align2::LEFT_TOP,
                                            format!("Slide {} ({}x)", hit.page + 1, hit.count),
                                            egui::FontId::proportional(11.5),
                                            t.primary.background,
                                        );
                                        ui.painter().text(
                                            pos2(row_rect.left() + 6.0, row_rect.top() + 19.0),
                                            egui::Align2::LEFT_TOP,
                                            &hit.snippet,
                                            egui::FontId::proportional(11.0),
                                            t.muted_foreground,
                                        );
                                        if resp.clicked() {
                                            self.active_hit_idx = idx;
                                            jump_to = Some(hit.page);
                                        }
                                    }
                                });
                        } else if !self.search_query.trim().is_empty() {
                            ui.add_space(4.0);
                            ui.add(
                                Label::new("No matches")
                                    .font(TextRole::Caption)
                                    .color(t.muted_foreground),
                            );
                        }
                    });
            });

        if close_search {
            self.show_search = false;
        }
        if let Some(p) = jump_to {
            self.go_to_page(p);
        }
    }

    fn show_toast(&mut self, ctx: &egui::Context) {
        let Some(toast) = &self.toast else {
            return;
        };
        if Instant::now() >= toast.expires_at {
            self.toast = None;
            return;
        }
        let t = tokens(ctx);
        egui::Area::new(egui::Id::unique("fastpdf-toast"))
            .order(Order::Tooltip)
            .anchor(egui::Align2::CENTER_BOTTOM, vec2(0.0, -54.0))
            .interactable(false)
            .show(ctx, |ui| {
                Frame::new()
                    .fill(if toast.is_error {
                        t.danger.background
                    } else {
                        t.popover
                    })
                    .corner_radius(CornerRadius::same(8))
                    .stroke(Stroke::new(1.0, t.border))
                    .inner_margin(Margin::symmetric(12, 7))
                    .show(ui, |ui| {
                        ui.add(
                            Label::new(&toast.text)
                                .font(TextRole::Caption)
                                .color(if toast.is_error {
                                    t.danger.foreground
                                } else {
                                    t.foreground
                                }),
                        );
                    });
            });
    }

    fn show_central(&mut self, ui: &mut Ui) {
        let t = tokens(ui.ctx());
        egui::CentralPanel::default()
            .frame(Frame::new().fill(t.background).inner_margin(Margin::ZERO))
            .show(ui, |ui| {
                if let Some(err) = self.fatal_error.clone() {
                    self.show_fatal_error(ui, &err);
                    return;
                }
                if self.pdf_path.is_none() {
                    self.show_empty_state(ui);
                    return;
                }
                if self.pages.is_empty() {
                    ui.centered_and_justified(|ui| {
                        ui.add(
                            Label::new("Loading...")
                                .font(TextRole::Body)
                                .color(t.muted_foreground),
                        );
                    });
                    return;
                }

                match self.view_mode {
                    ViewMode::Single => self.show_single_slide(ui),
                    ViewMode::Continuous => self.show_continuous(ui),
                    ViewMode::Grid => self.show_grid(ui),
                }
            });
    }

    fn show_fatal_error(&self, ui: &mut Ui, err: &str) {
        let t = tokens(ui.ctx());
        ui.centered_and_justified(|ui| {
            Frame::new()
                .fill(t.popover)
                .corner_radius(CornerRadius::same(10))
                .stroke(Stroke::new(1.0, t.danger.background))
                .inner_margin(Margin::same(20))
                .show(ui, |ui| {
                    ui.set_max_width(480.0);
                    ui.add(
                        Label::new("PDFium Unavailable")
                            .font(TextRole::Title)
                            .color(t.foreground),
                    );
                    ui.add_space(6.0);
                    ui.add(Label::new(err).font(TextRole::Body).color(t.muted_foreground));
                });
        });
    }

    fn show_empty_state(&mut self, ui: &mut Ui) {
        let t = tokens(ui.ctx());
        let mut open_clicked = false;
        ui.centered_and_justified(|ui| {
            Frame::new()
                .fill(t.popover)
                .corner_radius(CornerRadius::same(12))
                .stroke(Stroke::new(1.0, t.border))
                .inner_margin(Margin::same(28))
                .show(ui, |ui| {
                    ui.set_max_width(360.0);
                    ui.vertical_centered(|ui| {
                        ui.add(Label::new("fastpdf").font(TextRole::Title).color(t.foreground));
                        ui.add_space(6.0);
                        ui.add(
                            Label::new("Drop a PDF here to start.")
                                .font(TextRole::Body)
                                .color(t.muted_foreground),
                        );
                        ui.add_space(16.0);
                        if ui
                            .add(
                                Button::primary("Open PDF")
                                    .icon(Icon::Open.image(t.primary.foreground, 15.0)),
                            )
                            .clicked()
                        {
                            open_clicked = true;
                        }
                    });
                });
        });
        if open_clicked {
            self.pick_and_open_pdf();
        }
    }

    fn show_single_slide(&mut self, ui: &mut Ui) {
        let page_idx = self.current_page.min(self.pages.len() - 1);
        let meta = self.pages[page_idx];
        let viewport = ui.available_rect_before_wrap();
        if (viewport.size() - self.last_viewport_size).length_sq() > 1.0 {
            self.last_viewport_size = viewport.size();
            ui.ctx().request_repaint();
        }

        let max_w = (viewport.width() - 8.0).max(120.0);
        let max_h = (viewport.height() - 8.0).max(120.0);

        let aspect = meta.aspect();
        let fit_w = if max_w * aspect <= max_h {
            max_w
        } else {
            max_h / aspect
        };

        let (scroll_delta, ctrl_down) = ui.input(|i| (i.smooth_scroll_delta, i.modifiers.ctrl));
        let hovered_viewport = ui.rect_contains_pointer(viewport);
        if hovered_viewport {
            if ctrl_down && scroll_delta.y.abs() > 0.1 {
                self.fit_mode = false;
                let factor = (1.0 + scroll_delta.y * 0.0025).clamp(0.8, 1.25);
                self.zoom_target = (self.zoom_target * factor).clamp(0.25, 5.0);
            } else if !ctrl_down && self.fit_mode && scroll_delta.y.abs() > 24.0 {
                if scroll_delta.y < 0.0 && page_idx + 1 < self.pages.len() {
                    self.go_to_page(page_idx + 1);
                    return;
                } else if scroll_delta.y > 0.0 && page_idx > 0 {
                    self.go_to_page(page_idx - 1);
                    return;
                }
            } else if !self.fit_mode {
                self.pan_offset += scroll_delta * 0.8;
            }
        }

        let draw_w = fit_w * if self.fit_mode { 1.0 } else { self.zoom };
        let draw_h = draw_w * aspect;
        if self.fit_mode {
            self.pan_offset = Vec2::ZERO;
        } else {
            let lim_x = ((draw_w - viewport.width()) * 0.5 + 80.0).max(0.0);
            let lim_y = ((draw_h - viewport.height()) * 0.5 + 80.0).max(0.0);
            self.pan_offset.x = self.pan_offset.x.clamp(-lim_x, lim_x);
            self.pan_offset.y = self.pan_offset.y.clamp(-lim_y, lim_y);
        }

        let page_rect = Rect::from_center_size(
            viewport.center() + self.pan_offset,
            vec2(draw_w, draw_h),
        );

        let ppp = ui.ctx().pixels_per_point();
        let desired_bucket = quantize_width_px(draw_w * ppp);
        self.request_page_and_neighbors(page_idx, desired_bucket);

        let resp = ui.allocate_rect(viewport, Sense::click_and_drag());
        if resp.double_clicked() && self.tool == Tool::Hand {
            self.reset_zoom();
        }
        self.render_page_surface(ui, page_idx, page_rect, desired_bucket);
        self.handle_page_interaction(ui, page_idx, page_rect, &resp, true);
    }

    fn show_continuous(&mut self, ui: &mut Ui) {
        let viewport = ui.available_rect_before_wrap();
        let (scroll_delta, ctrl_down) = ui.input(|i| (i.smooth_scroll_delta, i.modifiers.ctrl));
        if ctrl_down && ui.rect_contains_pointer(viewport) && scroll_delta.y.abs() > 0.1 {
            self.fit_mode = false;
            let factor = (1.0 + scroll_delta.y * 0.0025).clamp(0.8, 1.25);
            self.zoom_target = (self.zoom_target * factor).clamp(0.25, 4.0);
        }

        let base_w = (viewport.width() - 32.0).clamp(240.0, 1280.0);
        let page_w = base_w * if self.fit_mode { 1.0 } else { self.zoom };
        let gap = 12.0;
        let ppp = ui.ctx().pixels_per_point();
        let desired_bucket = quantize_width_px(page_w * ppp);

        let mut page_tops = Vec::with_capacity(self.pages.len());
        let mut total_h = 12.0f32;
        for meta in &self.pages {
            let h = page_w * meta.aspect();
            page_tops.push((total_h, h));
            total_h += h + gap;
        }

        let mut scroll_area = egui::ScrollArea::both()
            .id_salt("fastpdf-continuous")
            .auto_shrink([false, false]);

        if let Some(target) = self.pending_scroll_to_page.take()
            && let Some(&(top, _)) = page_tops.get(target)
        {
            scroll_area = scroll_area.vertical_scroll_offset((top - 8.0).max(0.0));
        }

        let mut visible_center_page = self.current_page;
        let mut best_center_dist = f32::MAX;

        scroll_area.show_viewport(ui, |ui, vp_rect| {
            let canvas_w = (page_w + 32.0).max(vp_rect.width());
            let (canvas_rect, _) = ui.allocate_exact_size(vec2(canvas_w, total_h), Sense::hover());
            let view_mid_y = vp_rect.center().y;

            for (page_idx, &(top_off, h)) in page_tops.iter().enumerate() {
                if top_off + h < vp_rect.top() - 200.0 || top_off > vp_rect.bottom() + 200.0 {
                    continue;
                }

                let page_x = canvas_rect.center().x - page_w * 0.5;
                let page_rect = Rect::from_min_size(
                    pos2(page_x, canvas_rect.top() + top_off),
                    vec2(page_w, h),
                );
                let dist = (page_rect.center().y - view_mid_y).abs();
                if dist < best_center_dist {
                    best_center_dist = dist;
                    visible_center_page = page_idx;
                }

                let is_primary = dist < h * 0.75;
                self.cache
                    .ensure_page(&self.worker, self.doc_id, page_idx, desired_bucket, is_primary);
                self.render_page_surface(ui, page_idx, page_rect, desired_bucket);

                if self.tool != Tool::Hand {
                    let resp = ui.interact(
                        page_rect,
                        egui::Id::unique(("cont-page", page_idx)),
                        Sense::click_and_drag(),
                    );
                    self.handle_page_interaction(ui, page_idx, page_rect, &resp, false);
                }
            }
        });

        if visible_center_page != self.current_page {
            self.current_page = visible_center_page;
            if !self.page_jump_focused {
                self.page_jump_buf = format!("{}", visible_center_page + 1);
            }
        }
    }

    fn show_grid(&mut self, ui: &mut Ui) {
        let t = tokens(ui.ctx());
        let avail_w = (ui.available_width() - 32.0).max(200.0);
        let cols = (avail_w / 230.0).floor().max(2.0) as usize;
        let gap = 12.0;
        let card_w = (avail_w - gap * (cols as f32 - 1.0)) / cols as f32;
        let avg_aspect = self
            .pages
            .first()
            .map_or(0.6, |m| m.aspect().clamp(0.45, 1.45));
        let thumb_h = card_w * avg_aspect;
        let row_h = thumb_h + 28.0;
        let row_count = self.pages.len().div_ceil(cols);
        let mut jump_to = None;

        egui::ScrollArea::vertical()
            .id_salt("fastpdf-grid")
            .auto_shrink([false, false])
            .show_rows(ui, row_h + gap, row_count, |ui, row_range| {
                ui.add_space(16.0);
                for row in row_range {
                    ui.horizontal(|ui| {
                        ui.add_space(16.0);
                        for col in 0..cols {
                            let page_idx = row * cols + col;
                            if page_idx >= self.pages.len() {
                                break;
                            }
                            let (card_rect, resp) =
                                ui.allocate_exact_size(vec2(card_w, row_h), Sense::click());
                            let is_current = page_idx == self.current_page;
                            let has_ink = self.annotations.has_annotations(page_idx);

                            ui.painter().rect_filled(
                                card_rect,
                                CornerRadius::same(8),
                                if is_current || resp.hovered() {
                                    t.secondary.background
                                } else {
                                    t.popover
                                },
                            );
                            if is_current {
                                ui.painter().rect_stroke(
                                    card_rect,
                                    CornerRadius::same(8),
                                    Stroke::new(2.0, t.primary.background),
                                    egui::StrokeKind::Inside,
                                );
                            }

                            let img_rect = Rect::from_min_size(
                                card_rect.min + vec2(5.0, 5.0),
                                vec2(card_w - 10.0, thumb_h - 4.0),
                            );
                            self.cache.ensure_thumb(&self.worker, self.doc_id, page_idx);
                            if let Some(tex) = self.cache.thumbnail(page_idx) {
                                paint_texture_fit(
                                    ui.painter(),
                                    tex.id(),
                                    img_rect,
                                    CornerRadius::same(4),
                                );
                            } else {
                                ui.painter()
                                    .rect_filled(img_rect, CornerRadius::same(4), t.muted);
                            }

                            ui.painter().text(
                                pos2(card_rect.left() + 8.0, card_rect.bottom() - 16.0),
                                egui::Align2::LEFT_TOP,
                                format!("{}", page_idx + 1),
                                egui::FontId::proportional(11.5),
                                if is_current {
                                    t.foreground
                                } else {
                                    t.muted_foreground
                                },
                            );
                            if has_ink {
                                ui.painter().circle_filled(
                                    pos2(card_rect.right() - 11.0, card_rect.bottom() - 11.0),
                                    3.0,
                                    Color32::from_rgb(245, 158, 11),
                                );
                            }
                            if resp.clicked() {
                                jump_to = Some(page_idx);
                            }
                            ui.add_space(gap - 6.0);
                        }
                    });
                    ui.add_space(gap - 6.0);
                }
                ui.add_space(54.0);
            });

        if let Some(p) = jump_to {
            self.go_to_page(p);
        }
    }

    fn request_page_and_neighbors(&mut self, page: usize, width_bucket: u32) {
        self.cache
            .ensure_page(&self.worker, self.doc_id, page, width_bucket, true);
        if page + 1 < self.pages.len() {
            self.cache
                .ensure_page(&self.worker, self.doc_id, page + 1, width_bucket, false);
        }
        if page > 0 {
            self.cache
                .ensure_page(&self.worker, self.doc_id, page - 1, width_bucket, false);
        }
        if page + 2 < self.pages.len() {
            self.cache
                .ensure_page(&self.worker, self.doc_id, page + 2, width_bucket, false);
        }
    }

    fn render_page_surface(
        &mut self,
        ui: &mut Ui,
        page_idx: usize,
        page_rect: Rect,
        desired_bucket: u32,
    ) {
        let t = tokens(ui.ctx());
        let painter = ui.painter();

        let shadow_rect = page_rect.translate(vec2(0.0, 2.0));
        painter.rect_filled(
            shadow_rect,
            CornerRadius::same(4),
            Color32::from_black_alpha(if self.dark_mode { 90 } else { 24 }),
        );
        painter.rect_filled(page_rect, CornerRadius::same(2), Color32::WHITE);

        let (tex_opt, _exact) = self.cache.best_for_page(page_idx, desired_bucket);
        if let Some(tex) = tex_opt {
            painter.image(
                tex.id(),
                page_rect,
                Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                Color32::WHITE,
            );
        } else {
            self.cache.ensure_thumb(&self.worker, self.doc_id, page_idx);
            painter.text(
                page_rect.center(),
                egui::Align2::CENTER_CENTER,
                format!("Slide {}", page_idx + 1),
                egui::FontId::proportional(14.0),
                t.muted_foreground,
            );
        }

        let strokes = self.annotations.page_strokes(page_idx);
        for stroke in strokes
            .iter()
            .filter(|s| s.kind == StrokeKind::Highlighter)
            .chain(strokes.iter().filter(|s| s.kind == StrokeKind::Pen))
        {
            paint_stroke(painter, page_rect, stroke);
        }

        if let Some(active) = &self.active_drawing
            && active.page == page_idx
        {
            paint_stroke(painter, page_rect, &active.stroke);
        }
    }

    fn handle_page_interaction(
        &mut self,
        ui: &mut Ui,
        page_idx: usize,
        page_rect: Rect,
        resp: &egui::Response,
        allow_pan: bool,
    ) {
        let middle_drag = ui.input(|i| i.pointer.middle_down());
        if (self.tool == Tool::Hand || middle_drag) && allow_pan {
            if resp.hovered() && !self.fit_mode {
                ui.ctx().set_cursor_icon(if resp.dragged() {
                    CursorIcon::Grabbing
                } else {
                    CursorIcon::Grab
                });
            }
            if resp.dragged() && !self.fit_mode {
                self.pan_offset += resp.drag_delta();
            }
            return;
        }

        let pointer_pos = resp.interact_pointer_pos();
        match self.tool {
            Tool::Hand => {}
            Tool::Pen | Tool::Highlighter => {
                if resp.hovered() {
                    ui.ctx().set_cursor_icon(CursorIcon::Crosshair);
                }
                if (resp.drag_started() || (resp.clicked() && pointer_pos.is_some()))
                    && let Some(pos) = pointer_pos.filter(|p| page_rect.contains(*p))
                {
                    let norm = to_norm(pos, page_rect);
                    let (rgb, _) = PALETTE[self.active_color_idx()];
                    let (kind, width_rel, alpha) = if self.tool == Tool::Pen {
                        (StrokeKind::Pen, PEN_WIDTH_REL, 255)
                    } else {
                        (StrokeKind::Highlighter, HIGHLIGHTER_WIDTH_REL, 88)
                    };
                    self.active_drawing = Some(ActiveDrawing {
                        page: page_idx,
                        stroke: InkStroke {
                            kind,
                            color: [rgb.r(), rgb.g(), rgb.b(), alpha],
                            width_rel,
                            points: vec![norm],
                        },
                    });
                }
                if resp.dragged()
                    && let (Some(pos), Some(active)) =
                        (pointer_pos, self.active_drawing.as_mut())
                    && active.page == page_idx
                {
                    let norm = to_norm(pos, page_rect);
                    active.stroke.push_decimated(norm, 0.000_004);
                }
                if (resp.drag_stopped() || (resp.clicked() && self.active_drawing.is_some()))
                    && let Some(active) = self.active_drawing.take()
                {
                    self.annotations.add_stroke(active.page, active.stroke);
                    self.last_edit_at = Some(Instant::now());
                }
            }
            Tool::Eraser => {
                if let Some(hover) = resp.hover_pos() {
                    ui.ctx().set_cursor_icon(CursorIcon::None);
                    ui.painter().circle_stroke(
                        hover,
                        10.0,
                        Stroke::new(1.5, Color32::from_rgb(239, 68, 68)),
                    );
                }
                if (resp.clicked() || resp.dragged())
                    && let Some(pos) = pointer_pos.filter(|p| page_rect.contains(*p))
                {
                    let norm = to_norm(pos, page_rect);
                    let aspect = page_rect.height() / page_rect.width().max(1.0);
                    let radius_x = 12.0 / page_rect.width().max(1.0);
                    if self.annotations.erase_at(page_idx, norm, radius_x, aspect) {
                        self.last_edit_at = Some(Instant::now());
                    }
                }
            }
        }
    }
}

impl eframe::App for FastPdfApp {
    fn ui(&mut self, ui: &mut Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.scrolling.apply(&ctx);
        self.tick_smooth_zoom(&ctx);
        self.process_worker_events(&ctx);
        self.handle_dropped_files(&ctx);
        self.handle_shortcuts(&ctx);
        self.maybe_autosave();

        self.show_titlebar(ui);
        fastframe_titlebar::window_menu(frame, &ctx);

        self.show_central(ui);
        self.show_fullscreen_hud(&ctx);
        self.show_bottom_scrubber_pill(&ctx);
        self.show_search_overlay(&ctx);
        self.show_toast(&ctx);

        if self.toast.is_some() {
            ctx.request_repaint_after(Duration::from_millis(200));
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.flush_annotations_if_dirty();
        self.file_writer.flush(fastframe_file::FLUSH_TIMEOUT);
    }
}

fn to_norm(pos: Pos2, page_rect: Rect) -> NormPoint {
    let x = (pos.x - page_rect.left()) / page_rect.width().max(1.0);
    let y = (pos.y - page_rect.top()) / page_rect.height().max(1.0);
    NormPoint::new(x, y).clamped()
}

fn from_norm(pt: NormPoint, page_rect: Rect) -> Pos2 {
    pos2(
        page_rect.left() + pt.x * page_rect.width(),
        page_rect.top() + pt.y * page_rect.height(),
    )
}

fn paint_stroke(painter: &egui::Painter, page_rect: Rect, stroke: &InkStroke) {
    if stroke.points.is_empty() {
        return;
    }
    let alpha = match stroke.kind {
        StrokeKind::Highlighter => stroke.color[3].min(88),
        StrokeKind::Pen => stroke.color[3],
    };
    let color = Color32::from_rgba_unmultiplied(
        stroke.color[0],
        stroke.color[1],
        stroke.color[2],
        alpha,
    );
    let width = (stroke.width_rel * page_rect.width()).max(1.2);
    let smoothed = smooth_points(&stroke.points);

    if smoothed.len() == 1 {
        painter.circle_filled(from_norm(smoothed[0], page_rect), width * 0.5, color);
        return;
    }

    let screen_pts: Vec<Pos2> = smoothed.into_iter().map(|p| from_norm(p, page_rect)).collect();
    painter.add(Shape::line(screen_pts, Stroke::new(width, color)));
}

fn paint_texture_fit(
    painter: &egui::Painter,
    tex_id: TextureId,
    rect: Rect,
    rounding: CornerRadius,
) {
    painter.rect_filled(rect, rounding, Color32::WHITE);
    painter.image(
        tex_id,
        rect,
        Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
        Color32::WHITE,
    );
}
