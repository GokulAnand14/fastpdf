use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use egui::{
    Align, Color32, CornerRadius, CursorIcon, Frame, Key, Margin, Modifiers, Order, Pos2, Rect,
    Sense, Shape, Stroke, StrokeKind, TextureId, Ui, Vec2, ViewportCommand, pos2, vec2,
};
use fastframe_file::{Access, Writer};
use fastframe_scroll::Scrolling;
use fastframe_ui::{
    Input, Label, Look, Separator, TextRole, Tooltip, TooltipPlacement, tokens,
};

use crate::annotations::{
    AnnotationStore, NormPoint, Stroke as InkStroke, StrokeKind as InkKind, sidecar_path,
    smooth_points,
};
use crate::icons::Icon;
use crate::pdf_engine::{
    PageMeta, PageTextureCache, PdfWorker, SearchHit, WorkerEvent, quantize_width_px,
};

const IDLE_HIDE_SECS: f32 = 2.2;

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
    grid_cols: usize,
    pending_grid_scroll: bool,

    hud_pinned_off: bool,
    hud_alpha: f32,
    last_activity: Instant,
    last_pointer_pos: Option<Pos2>,
    scrub_dragging: bool,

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

        // Load bundled Inter immediately (0ms) instead of scanning 700+ C:\Windows\Fonts on UI thread;
        // warm system script fallbacks asynchronously after first frame.
        let mut fonts = fastframe_fonts::FontSetup::default()
            .system_fallbacks(false)
            .definitions();
        let rendering = fastframe_text::detect();
        rendering.apply_to(&mut fonts);
        cc.egui_ctx.set_fonts(fonts);

        let bg_ctx = cc.egui_ctx.clone();
        std::thread::Builder::new()
            .name("fastpdf-fonts".into())
            .spawn(move || {
                let mut full = fastframe_fonts::FontSetup::default().definitions();
                rendering.apply_to(&mut full);
                bg_ctx.set_fonts(full);
                bg_ctx.request_repaint();
            })
            .ok();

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
            grid_cols: 4,
            pending_grid_scroll: false,

            hud_pinned_off: false,
            hud_alpha: 1.0,
            last_activity: Instant::now(),
            last_pointer_pos: None,
            scrub_dragging: false,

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
        self.last_activity = Instant::now();

        self.save_last_opened_path(&path);
        self.worker
            .open(self.doc_id, path, self.current_page, 1408);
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
        self.last_activity = Instant::now();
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

    /// Tracks pointer movement and hover over HUD zones to drive smooth Liquid Glass fade in/out.
    fn update_hud_visibility(&mut self, ctx: &egui::Context) {
        let screen = ctx.content_rect();
        let (hover_pos, any_down, scroll_moved, key_pressed) = ctx.input(|i| {
            (
                i.pointer.hover_pos(),
                i.pointer.any_down(),
                i.smooth_scroll_delta.length_sq() > 0.5,
                i.events
                    .iter()
                    .any(|e| matches!(e, egui::Event::Key { pressed: true, .. })),
            )
        });

        let pointer_moved = match (self.last_pointer_pos, hover_pos) {
            (Some(prev), Some(curr)) => (curr - prev).length_sq() > 1.5,
            (None, Some(_)) => true,
            _ => false,
        };
        if hover_pos.is_some() {
            self.last_pointer_pos = hover_pos;
        }

        // Only count movement/input as activity when not actively drawing on the slide.
        if (pointer_moved || scroll_moved || key_pressed) && self.active_drawing.is_none() {
            self.last_activity = Instant::now();
        }

        let hovering_hud_zone = hover_pos.is_some_and(|p| {
            let in_top_band = p.y <= screen.top() + 68.0;
            let in_bottom_band = p.y >= screen.bottom() - 74.0;
            let hovered_on_page = screen.contains(p);
            hovered_on_page && (in_top_band || in_bottom_band)
        });

        let hovering_canvas = hover_pos.is_some_and(|p| screen.contains(p));
        let recently_active = self.last_activity.elapsed().as_secs_f32() < IDLE_HIDE_SECS;

        let should_show = if self.hud_pinned_off {
            false
        } else if self.pages.is_empty() {
            true
        } else if self.active_drawing.is_some() {
            false
        } else {
            self.scrub_dragging
                || self.page_jump_focused
                || self.show_search
                || hovering_hud_zone
                || (hovering_canvas && (recently_active || any_down))
        };

        let target = if should_show { 1.0 } else { 0.0 };
        let diff = target - self.hud_alpha;
        if diff.abs() > 0.01 {
            let speed = if target > self.hud_alpha { 0.24 } else { 0.14 };
            self.hud_alpha += diff * speed;
            ctx.request_repaint();
        } else {
            self.hud_alpha = target;
        }

        if should_show && !self.pages.is_empty() && !hovering_hud_zone {
            ctx.request_repaint_after(Duration::from_millis(250));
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
                    page_count,
                    initial_page,
                    initial_meta,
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
                    self.pages = vec![initial_meta; page_count];
                    if !self.pages.is_empty() {
                        self.current_page = initial_page.min(self.pages.len() - 1);
                        self.page_jump_buf = format!("{}", self.current_page + 1);
                    }
                }
                WorkerEvent::PageMetasBatch {
                    doc_id,
                    start,
                    metas,
                } => {
                    if doc_id != self.doc_id {
                        continue;
                    }
                    for (offset, meta) in metas.into_iter().enumerate() {
                        if let Some(slot) = self.pages.get_mut(start + offset) {
                            *slot = meta;
                        }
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
            } else if self.hud_pinned_off {
                self.hud_pinned_off = false;
            } else if Self::is_fullscreen(ctx) {
                self.toggle_fullscreen(ctx);
            } else if self.view_mode == ViewMode::Grid {
                self.view_mode = ViewMode::Single;
            } else if self.tool != Tool::Hand {
                self.tool = Tool::Hand;
            }
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Tab)) {
            self.hud_pinned_off = !self.hud_pinned_off;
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

        if self.view_mode == ViewMode::Grid && !self.pages.is_empty() {
            let cols = self.grid_cols.max(1);
            let mut moved = false;
            if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::D) || i.consume_key(Modifiers::NONE, Key::ArrowRight))
                && self.current_page + 1 < self.pages.len()
            {
                self.current_page += 1;
                moved = true;
            }
            if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::A) || i.consume_key(Modifiers::NONE, Key::ArrowLeft))
                && self.current_page > 0
            {
                self.current_page -= 1;
                moved = true;
            }
            if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::S) || i.consume_key(Modifiers::NONE, Key::ArrowDown))
                && self.current_page + cols < self.pages.len()
            {
                self.current_page += cols;
                moved = true;
            }
            if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::W) || i.consume_key(Modifiers::NONE, Key::ArrowUp))
                && self.current_page >= cols
            {
                self.current_page -= cols;
                moved = true;
            }
            if moved {
                self.pending_grid_scroll = true;
                if !self.page_jump_focused {
                    self.page_jump_buf = format!("{}", self.current_page + 1);
                }
            }
            if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter) || i.consume_key(Modifiers::NONE, Key::Space)) {
                self.view_mode = ViewMode::Single;
            }
        } else if self.view_mode != ViewMode::Grid && !self.pages.is_empty() {
            let single_fit = self.view_mode == ViewMode::Single && self.fit_mode;
            let next = ctx.input_mut(|i| {
                i.consume_key(Modifiers::NONE, Key::ArrowRight)
                    || i.consume_key(Modifiers::NONE, Key::PageDown)
                    || i.consume_key(Modifiers::NONE, Key::Space)
                    || (self.fit_mode && i.consume_key(Modifiers::NONE, Key::D))
                    || (single_fit && i.consume_key(Modifiers::NONE, Key::S))
            });
            let prev = ctx.input_mut(|i| {
                i.consume_key(Modifiers::NONE, Key::ArrowLeft)
                    || i.consume_key(Modifiers::NONE, Key::PageUp)
                    || i.consume_key(Modifiers::SHIFT, Key::Space)
                    || (self.fit_mode && i.consume_key(Modifiers::NONE, Key::A))
                    || (single_fit && i.consume_key(Modifiers::NONE, Key::W))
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

    /// Seamless macOS-style top window drag strip + edge resize + floating Liquid Glass pills.
    fn show_seamless_window_and_hud(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        let screen = ctx.content_rect();
        let is_fs = Self::is_fullscreen(&ctx);
        let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));

        // Seamless invisible drag strip along the top edge (behind the floating glass pills)
        if !is_fs {
            let drag_rect = Rect::from_min_max(
                screen.min,
                pos2(screen.right(), screen.top() + 36.0),
            );
            fastframe_titlebar::drag(ui, drag_rect);
            fastframe_titlebar::resize(ui);
        }

        // Crisp 1px macOS-like window rim when restored (not maximized/fullscreen)
        if !is_fs && !maximized {
            let rim = if self.dark_mode {
                Color32::from_white_alpha(26)
            } else {
                Color32::from_black_alpha(28)
            };
            ui.painter().rect_stroke(
                screen.shrink(0.5),
                CornerRadius::ZERO,
                Stroke::new(1.0, rim),
                StrokeKind::Inside,
            );
        }

        if self.hud_alpha <= 0.01 {
            return;
        }

        let alpha = self.hud_alpha;
        let slide_top = -8.0 * (1.0 - alpha);

        // Top-right Liquid Glass capsule: doc title + Open + macOS traffic lights
        if !is_fs {
            self.show_mac_right_pill(&ctx, alpha, slide_top);
        }

        // Top-center Liquid Glass capsule: compact tools + Grid + Export + Fullscreen
        if !self.pages.is_empty() {
            self.show_center_tool_pill(&ctx, alpha, slide_top, is_fs);
        }

        // Bottom-center Liquid Glass scrubber capsule
        if !self.pages.is_empty() {
            self.show_liquid_scrubber_pill(&ctx, alpha);
        }
    }

    fn show_mac_right_pill(&mut self, ctx: &egui::Context, alpha: f32, slide_y: f32) {
        let t = tokens(ctx);
        let has_doc = !self.pages.is_empty();
        let compact = ctx.content_rect().width() < 980.0;

        egui::Area::new(egui::Id::unique("fastpdf-mac-right-pill"))
            .order(Order::Foreground)
            .anchor(egui::Align2::RIGHT_TOP, vec2(-14.0, 12.0 + slide_y))
            .show(ctx, |ui| {
                let glass_idx = ui.painter().add(Shape::Noop);
                let inner_resp = Frame::new()
                    .inner_margin(Margin::symmetric(if compact { 10 } else { 12 }, 7))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = if compact { 6.0 } else { 8.0 };

                            if !compact {
                                let title_text = if has_doc {
                                    trim_title(&self.pdf_title, 18)
                                } else {
                                    "fastpdf".to_owned()
                                };
                                ui.add(
                                    Label::new(title_text)
                                        .font(TextRole::Headline)
                                        .color(t.foreground.gamma_multiply(alpha))
                                        .max_lines(1),
                                );
                            }

                            if self.glass_icon_button(
                                ui,
                                Icon::Open,
                                false,
                                t.foreground.gamma_multiply(0.88 * alpha),
                                alpha,
                                "Open PDF",
                                Some("Ctrl+O"),
                            ) {
                                self.pick_and_open_pdf();
                            }

                            // Subtle glass divider
                            let (div_rect, _) =
                                ui.allocate_exact_size(vec2(1.0, 14.0), Sense::hover());
                            ui.painter().line_segment(
                                [div_rect.center_top(), div_rect.center_bottom()],
                                Stroke::new(
                                    1.0,
                                    t.foreground.gamma_multiply(0.16 * alpha),
                                ),
                            );

                            // macOS-style traffic lights on the right (Minimize, Fullscreen, Close)
                            let (lights_rect, lights_resp) =
                                ui.allocate_exact_size(vec2(54.0, 16.0), Sense::hover());
                            let group_hovered = lights_resp.hovered();

                            let dots = [
                                (
                                    pos2(lights_rect.left() + 7.0, lights_rect.center().y),
                                    Color32::from_rgb(254, 188, 46),
                                    "Minimize",
                                    1u8,
                                ),
                                (
                                    pos2(lights_rect.left() + 26.0, lights_rect.center().y),
                                    Color32::from_rgb(40, 200, 64),
                                    "Fullscreen",
                                    2u8,
                                ),
                                (
                                    pos2(lights_rect.left() + 45.0, lights_rect.center().y),
                                    Color32::from_rgb(255, 95, 87),
                                    "Close",
                                    0u8,
                                ),
                            ];

                            for (center, fill, label, kind) in dots {
                                let dot_rect = Rect::from_center_size(center, vec2(14.0, 14.0));
                                let resp = ui.interact(
                                    dot_rect,
                                    egui::Id::unique(("mac-light", kind)),
                                    Sense::click(),
                                );
                                let show_glyph = group_hovered || resp.hovered();

                                let col = fill.gamma_multiply(alpha);
                                ui.painter().circle_filled(center, 6.0, col);
                                ui.painter().circle_stroke(
                                    center,
                                    6.0,
                                    Stroke::new(
                                        0.8,
                                        Color32::from_black_alpha((75.0 * alpha) as u8),
                                    ),
                                );

                                if show_glyph {
                                    let glyph_col = Color32::from_rgba_unmultiplied(
                                        18,
                                        12,
                                        12,
                                        (220.0 * alpha) as u8,
                                    );
                                    let s = Stroke::new(1.3, glyph_col);
                                    match kind {
                                        0 => {
                                            ui.painter().line_segment(
                                                [center - vec2(2.4, 2.4), center + vec2(2.4, 2.4)],
                                                s,
                                            );
                                            ui.painter().line_segment(
                                                [
                                                    center + vec2(-2.4, 2.4),
                                                    center + vec2(2.4, -2.4),
                                                ],
                                                s,
                                            );
                                        }
                                        1 => {
                                            ui.painter().line_segment(
                                                [center - vec2(2.8, 0.0), center + vec2(2.8, 0.0)],
                                                s,
                                            );
                                        }
                                        _ => {
                                            ui.painter().line_segment(
                                                [center - vec2(2.2, 2.2), center + vec2(2.2, 2.2)],
                                                s,
                                            );
                                            ui.painter().line_segment(
                                                [center - vec2(2.2, 0.0), center - vec2(2.2, 2.2)],
                                                s,
                                            );
                                            ui.painter().line_segment(
                                                [center + vec2(0.0, 2.2), center + vec2(2.2, 2.2)],
                                                s,
                                            );
                                        }
                                    }
                                }

                                if resp.clicked() {
                                    match kind {
                                        0 => ctx.send_viewport_cmd(ViewportCommand::Close),
                                        1 => {
                                            ctx.send_viewport_cmd(ViewportCommand::Minimized(true));
                                        }
                                        _ => {
                                            if ui.input(|i| i.modifiers.alt) {
                                                let max = ctx.input(|i| {
                                                    i.viewport().maximized.unwrap_or(false)
                                                });
                                                ctx.send_viewport_cmd(ViewportCommand::Maximized(
                                                    !max,
                                                ));
                                            } else {
                                                self.toggle_fullscreen(ctx);
                                            }
                                        }
                                    }
                                }
                                Tooltip::new(label)
                                    .placement(TooltipPlacement::Bottom)
                                    .show(resp);
                            }
                        });
                    });

                let pill_rect = inner_resp.response.rect;
                paint_liquid_glass_at(
                    ui,
                    glass_idx,
                    pill_rect,
                    CornerRadius::same(99),
                    alpha,
                    self.dark_mode,
                );
            });
    }

    fn show_center_tool_pill(
        &mut self,
        ctx: &egui::Context,
        alpha: f32,
        slide_y: f32,
        is_fs: bool,
    ) {
        let t = tokens(ctx);
        let fg = t.foreground.gamma_multiply(alpha);
        let muted = t.muted_foreground.gamma_multiply(alpha);
        let screen_w = ctx.content_rect().width();
        let compact = !is_fs && screen_w < 980.0;
        let tight = screen_w < 780.0;
        let (anchor, offset) = if compact {
            (egui::Align2::LEFT_TOP, vec2(12.0, 12.0 + slide_y))
        } else {
            (egui::Align2::CENTER_TOP, vec2(0.0, 12.0 + slide_y))
        };

        egui::Area::new(egui::Id::unique("fastpdf-glass-tools"))
            .order(Order::Foreground)
            .anchor(anchor, offset)
            .show(ctx, |ui| {
                let glass_idx = ui.painter().add(Shape::Noop);
                let inner_resp = Frame::new()
                    .inner_margin(Margin::symmetric(if tight { 7 } else { 10 }, 5))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = if tight { 1.5 } else { 3.0 };

                            if is_fs {
                                if self.glass_icon_button(
                                    ui,
                                    Icon::Open,
                                    false,
                                    fg,
                                    alpha,
                                    "Open PDF",
                                    Some("Ctrl+O"),
                                ) {
                                    self.pick_and_open_pdf();
                                }
                                ui.add(Separator::vertical().length(14.0));
                            }

                            if self.glass_icon_button(
                                ui,
                                Icon::Hand,
                                self.tool == Tool::Hand,
                                fg,
                                alpha,
                                "Pan",
                                Some("V"),
                            ) {
                                self.tool = Tool::Hand;
                            }
                            if self.glass_icon_button(
                                ui,
                                Icon::Pen,
                                self.tool == Tool::Pen,
                                fg,
                                alpha,
                                "Pen",
                                Some("P"),
                            ) {
                                self.tool = Tool::Pen;
                            }
                            if self.glass_icon_button(
                                ui,
                                Icon::Highlighter,
                                self.tool == Tool::Highlighter,
                                fg,
                                alpha,
                                "Highlight",
                                Some("H"),
                            ) {
                                self.tool = Tool::Highlighter;
                            }
                            if self.glass_icon_button(
                                ui,
                                Icon::Eraser,
                                self.tool == Tool::Eraser,
                                fg,
                                alpha,
                                "Eraser",
                                Some("E"),
                            ) {
                                self.tool = Tool::Eraser;
                            }

                            if matches!(self.tool, Tool::Pen | Tool::Highlighter) {
                                ui.add_space(4.0);
                                self.show_color_swatches(ui, alpha);
                            }

                            if self.annotations.can_undo() {
                                ui.add_space(2.0);
                                ui.add(Separator::vertical().length(14.0));
                                ui.add_space(2.0);
                                if self.glass_icon_button(
                                    ui,
                                    Icon::Undo,
                                    false,
                                    fg,
                                    alpha,
                                    "Undo",
                                    Some("Ctrl+Z"),
                                ) && let Some(p) = self.annotations.undo()
                                {
                                    self.last_edit_at = Some(Instant::now());
                                    self.go_to_page(p);
                                }
                            }

                            if self.view_mode != ViewMode::Grid {
                                ui.add(Separator::vertical().length(14.0));
                                ui.add_space(2.0);

                                if self.glass_icon_button(
                                    ui,
                                    Icon::ZoomOut,
                                    false,
                                    fg,
                                    alpha,
                                    "Zoom out",
                                    Some("Ctrl+-"),
                                ) {
                                    self.fit_mode = false;
                                    self.zoom_target = (self.zoom_target / 1.2).clamp(0.25, 5.0);
                                }

                                let zoom_label = if self.fit_mode {
                                    "Fit".to_owned()
                                } else {
                                    format!("{:.0}%", self.zoom_target * 100.0)
                                };
                                let (zrect, zresp) =
                                    ui.allocate_exact_size(vec2(38.0, 22.0), Sense::click());
                                if zresp.hovered() {
                                    let fill = if self.dark_mode {
                                        Color32::from_white_alpha((24.0 * alpha) as u8)
                                    } else {
                                        Color32::from_black_alpha((14.0 * alpha) as u8)
                                    };
                                    ui.painter().rect_filled(zrect, CornerRadius::same(99), fill);
                                }
                                ui.painter().text(
                                    zrect.center(),
                                    egui::Align2::CENTER_CENTER,
                                    zoom_label,
                                    egui::FontId::proportional(11.5),
                                    if self.fit_mode { muted } else { fg },
                                );
                                if zresp.clicked() {
                                    self.reset_zoom();
                                }
                                Tooltip::new("Reset zoom to fit")
                                    .shortcut("Ctrl+0")
                                    .placement(TooltipPlacement::Bottom)
                                    .show(zresp);

                                if self.glass_icon_button(
                                    ui,
                                    Icon::ZoomIn,
                                    false,
                                    fg,
                                    alpha,
                                    "Zoom in",
                                    Some("Ctrl++"),
                                ) {
                                    self.fit_mode = false;
                                    self.zoom_target = (self.zoom_target * 1.2).clamp(0.25, 5.0);
                                }
                            }

                            ui.add_space(2.0);
                            ui.add(Separator::vertical().length(14.0));
                            ui.add_space(2.0);

                            let grid_active = self.view_mode == ViewMode::Grid;
                            if self.glass_icon_button(
                                ui,
                                Icon::Grid,
                                grid_active,
                                fg,
                                alpha,
                                "All slides",
                                Some("G"),
                            ) {
                                self.view_mode = if grid_active {
                                    ViewMode::Single
                                } else {
                                    ViewMode::Grid
                                };
                            }

                            let exp_tint = if self.annotations.total_stroke_count() > 0 {
                                fg
                            } else {
                                muted
                            };
                            if self.glass_icon_button(
                                ui,
                                Icon::Export,
                                false,
                                exp_tint,
                                alpha,
                                "Export PDF",
                                Some("Ctrl+E"),
                            ) {
                                self.export_pdf();
                            }

                            let fs_icon = if is_fs {
                                Icon::ExitFullscreen
                            } else {
                                Icon::Fullscreen
                            };
                            if self.glass_icon_button(
                                ui,
                                fs_icon,
                                is_fs,
                                fg,
                                alpha,
                                if is_fs {
                                    "Exit fullscreen"
                                } else {
                                    "Fullscreen"
                                },
                                Some("F11"),
                            ) {
                                self.toggle_fullscreen(ctx);
                            }
                        });
                    });

                paint_liquid_glass_at(
                    ui,
                    glass_idx,
                    inner_resp.response.rect,
                    CornerRadius::same(99),
                    alpha,
                    self.dark_mode,
                );
            });
    }

    #[allow(clippy::too_many_arguments)]
    fn glass_icon_button(
        &self,
        ui: &mut Ui,
        icon: Icon,
        active: bool,
        tint: Color32,
        alpha: f32,
        tooltip: &str,
        shortcut: Option<&str>,
    ) -> bool {
        let (rect, resp) = ui.allocate_exact_size(vec2(26.0, 24.0), Sense::click());
        let hovered = resp.hovered();

        if active {
            let fill = if self.dark_mode {
                Color32::from_white_alpha((44.0 * alpha) as u8)
            } else {
                Color32::from_black_alpha((26.0 * alpha) as u8)
            };
            ui.painter().rect_filled(rect, CornerRadius::same(99), fill);
            ui.painter().rect_stroke(
                rect,
                CornerRadius::same(99),
                Stroke::new(0.8, Color32::from_white_alpha((75.0 * alpha) as u8)),
                StrokeKind::Inside,
            );
        } else if hovered {
            let fill = if self.dark_mode {
                Color32::from_white_alpha((22.0 * alpha) as u8)
            } else {
                Color32::from_black_alpha((14.0 * alpha) as u8)
            };
            ui.painter().rect_filled(rect, CornerRadius::same(99), fill);
        }

        let icon_rect = Rect::from_center_size(rect.center(), vec2(14.0, 14.0));
        let icon_tint = if active {
            Color32::from_rgba_unmultiplied(255, 255, 255, (245.0 * alpha) as u8)
        } else {
            tint
        };
        icon.image(icon_tint, 14.0).paint_at(ui, icon_rect);

        let mut tip = Tooltip::new(tooltip).placement(TooltipPlacement::Bottom);
        if let Some(sc) = shortcut {
            tip = tip.shortcut(sc);
        }
        tip.show(resp.clone());
        resp.clicked()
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

    fn show_color_swatches(&mut self, ui: &mut Ui, alpha: f32) {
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
                        1.4,
                        if selected {
                            t.foreground.gamma_multiply(alpha)
                        } else {
                            t.muted_foreground.gamma_multiply(alpha)
                        },
                    ),
                );
            }
            ui.painter()
                .circle_filled(center, radius, color.gamma_multiply(alpha));
            if resp.clicked() {
                self.set_active_color_idx(idx);
            }
            Tooltip::new(name)
                .placement(TooltipPlacement::Bottom)
                .show(resp);
        }
    }

    fn show_liquid_scrubber_pill(&mut self, ctx: &egui::Context, alpha: f32) {
        let t = tokens(ctx);
        let page_count = self.pages.len();
        let screen = ctx.content_rect();
        let pill_w = (screen.width() - 28.0)
            .min((screen.width() * 0.56).max(320.0))
            .clamp(220.0, 680.0);
        let slide_y = 10.0 * (1.0 - alpha);
        let mut jump_to = None;

        egui::Area::new(egui::Id::unique("fastpdf-scrubber-pill"))
            .order(Order::Foreground)
            .anchor(egui::Align2::CENTER_BOTTOM, vec2(0.0, -14.0 + slide_y))
            .show(ctx, |ui| {
                let glass_idx = ui.painter().add(Shape::Noop);
                let inner_resp = Frame::new()
                    .inner_margin(Margin::symmetric(16, 6))
                    .show(ui, |ui| {
                        ui.set_width(pill_w);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 10.0;

                            let track_w = (pill_w - 114.0).max(140.0);
                            let (track_hit_rect, resp) =
                                ui.allocate_exact_size(vec2(track_w, 22.0), Sense::click_and_drag());
                            self.scrub_dragging = resp.dragged();

                            let bar_rect = Rect::from_center_size(
                                track_hit_rect.center(),
                                vec2((track_w - 10.0).max(40.0), 5.5),
                            );

                            // Frosted glass track groove
                            let track_fill = if self.dark_mode {
                                Color32::from_white_alpha((32.0 * alpha) as u8)
                            } else {
                                Color32::from_black_alpha((26.0 * alpha) as u8)
                            };
                            ui.painter()
                                .rect_filled(bar_rect, CornerRadius::same(99), track_fill);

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
                                CornerRadius::same(99),
                                t.primary.background.gamma_multiply(0.9 * alpha),
                            );

                            // Annotated page markers along track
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
                                            Stroke::new(
                                                2.0,
                                                Color32::from_rgb(245, 158, 11).gamma_multiply(alpha),
                                            ),
                                        );
                                    }
                                }
                            }

                            // Liquid Glass droplet thumb
                            let thumb_x = bar_rect.left() + bar_rect.width() * frac;
                            let thumb_center = pos2(thumb_x, bar_rect.center().y);
                            let hovered_or_dragged = resp.hovered() || resp.dragged();
                            if hovered_or_dragged {
                                ui.painter().circle_filled(
                                    thumb_center,
                                    13.0,
                                    t.primary.background.gamma_multiply(0.24 * alpha),
                                );
                            }
                            let thumb_r = if hovered_or_dragged { 7.5 } else { 6.0 };
                            ui.painter().circle_filled(
                                thumb_center + vec2(0.0, 1.0),
                                thumb_r + 0.5,
                                Color32::from_black_alpha((70.0 * alpha) as u8),
                            );
                            ui.painter().circle_filled(
                                thumb_center,
                                thumb_r,
                                Color32::from_rgba_unmultiplied(
                                    250,
                                    252,
                                    255,
                                    (235.0 * alpha) as u8,
                                ),
                            );
                            ui.painter().circle_stroke(
                                thumb_center,
                                thumb_r,
                                Stroke::new(
                                    1.2,
                                    Color32::from_white_alpha((180.0 * alpha) as u8),
                                ),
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
                                    alpha,
                                );
                            }

                            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                                ui.add(
                                    Label::new(format!("/ {page_count}"))
                                        .font(TextRole::Caption)
                                        .color(t.muted_foreground.gamma_multiply(alpha)),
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

                paint_liquid_glass_at(
                    ui,
                    glass_idx,
                    inner_resp.response.rect,
                    CornerRadius::same(99),
                    alpha,
                    self.dark_mode,
                );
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
        alpha: f32,
    ) {
        let meta = self.pages[preview_page];
        let preview_w = 224.0;
        let preview_h = (preview_w * meta.aspect()).clamp(90.0, 260.0);
        let card_size = vec2(preview_w + 16.0, preview_h + 34.0);
        let screen = ctx.content_rect();
        let x = (cursor_x - card_size.x * 0.5)
            .clamp(screen.left() + 8.0, screen.right() - card_size.x - 8.0);
        let y = (bar_top - card_size.y - 16.0).max(screen.top() + 8.0);

        self.cache.ensure_thumb(&self.worker, self.doc_id, preview_page);
        let t = tokens(ctx);

        egui::Area::new(egui::Id::unique("fastpdf-scrub-preview"))
            .order(Order::Tooltip)
            .fixed_pos(pos2(x, y))
            .interactable(false)
            .show(ctx, |ui| {
                let glass_idx = ui.painter().add(Shape::Noop);
                let inner_resp = Frame::new().inner_margin(Margin::same(8)).show(ui, |ui| {
                    let img_rect = ui
                        .allocate_exact_size(vec2(preview_w, preview_h), Sense::hover())
                        .0;
                    if let Some(tex) = self.cache.thumbnail(preview_page) {
                        paint_texture_fit(
                            ui.painter(),
                            tex.id(),
                            img_rect,
                            CornerRadius::same(7),
                        );
                    } else {
                        ui.painter().rect_filled(
                            img_rect,
                            CornerRadius::same(7),
                            t.muted.gamma_multiply(alpha),
                        );
                    }
                    ui.add_space(5.0);
                    ui.horizontal(|ui| {
                        ui.add(
                            Label::new(format!("Slide {}", preview_page + 1))
                                .font(TextRole::Headline)
                                .color(t.foreground.gamma_multiply(alpha)),
                        );
                        if self.annotations.has_annotations(preview_page) {
                            ui.add(
                                Label::new("• Annotated")
                                    .font(TextRole::Caption)
                                    .color(
                                        Color32::from_rgb(245, 158, 11).gamma_multiply(alpha),
                                    ),
                            );
                        }
                    });
                });

                paint_liquid_glass_at(
                    ui,
                    glass_idx,
                    inner_resp.response.rect,
                    CornerRadius::same(14),
                    alpha,
                    self.dark_mode,
                );
            });
    }

    fn show_search_overlay(&mut self, ctx: &egui::Context) {
        if !self.show_search || self.pages.is_empty() {
            return;
        }
        let t = tokens(ctx);
        let screen = ctx.content_rect();
        let box_w = (screen.width() - 24.0).clamp(240.0, 320.0);
        let mut jump_to = None;
        let mut close_search = false;

        egui::Area::new(egui::Id::unique("fastpdf-search-box"))
            .order(Order::Foreground)
            .fixed_pos(pos2(
                (screen.right() - box_w - 14.0).max(screen.left() + 12.0),
                58.0,
            ))
            .show(ctx, |ui| {
                let glass_idx = ui.painter().add(Shape::Noop);
                let inner_resp = Frame::new().inner_margin(Margin::same(10)).show(ui, |ui| {
                    ui.set_width(box_w - 20.0);
                    ui.horizontal(|ui| {
                        let input_resp = Input::search(&mut self.search_query)
                            .placeholder("Find in slides...")
                            .width((box_w - 110.0).max(120.0))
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

                        if self.glass_icon_button(
                            ui,
                            Icon::Close,
                            false,
                            t.muted_foreground,
                            1.0,
                            "Close search",
                            Some("Esc"),
                        ) {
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
                                            CornerRadius::same(6),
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

                paint_liquid_glass_at(
                    ui,
                    glass_idx,
                    inner_resp.response.rect,
                    CornerRadius::same(14),
                    1.0,
                    self.dark_mode,
                );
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
            .anchor(egui::Align2::CENTER_BOTTOM, vec2(0.0, -58.0))
            .interactable(false)
            .show(ctx, |ui| {
                let glass_idx = ui.painter().add(Shape::Noop);
                let inner_resp = Frame::new()
                    .inner_margin(Margin::symmetric(14, 7))
                    .show(ui, |ui| {
                        ui.add(
                            Label::new(&toast.text)
                                .font(TextRole::Caption)
                                .color(if toast.is_error {
                                    t.danger.background
                                } else {
                                    t.foreground
                                }),
                        );
                    });

                paint_liquid_glass_at(
                    ui,
                    glass_idx,
                    inner_resp.response.rect,
                    CornerRadius::same(99),
                    1.0,
                    self.dark_mode,
                );
            });
    }

    fn show_central(&mut self, ui: &mut Ui) {
        let t = tokens(ui.ctx());
        let bg = if self.dark_mode {
            Color32::from_rgb(5, 5, 7)
        } else {
            t.background
        };
        egui::CentralPanel::default()
            .frame(Frame::new().fill(bg).inner_margin(Margin::ZERO))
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
                .corner_radius(CornerRadius::same(12))
                .stroke(Stroke::new(1.0, t.danger.background))
                .inner_margin(Margin::same(22))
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
                .corner_radius(CornerRadius::same(16))
                .stroke(Stroke::new(1.0, t.border))
                .inner_margin(Margin::same(32))
                .show(ui, |ui| {
                    ui.set_max_width((ui.available_width() - 32.0).min(360.0));
                    ui.vertical_centered(|ui| {
                        ui.add(Label::new("fastpdf").font(TextRole::Title).color(t.foreground));
                        ui.add_space(6.0);
                        ui.add(
                            Label::new("Drop a PDF here to start.")
                                .font(TextRole::Body)
                                .color(t.muted_foreground),
                        );
                        ui.add_space(18.0);
                        if ui
                            .add(
                                fastframe_ui::Button::primary("Open PDF")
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

        let (zoom_delta, scroll_delta, ctrl_down, hover_pos) = ui.input(|i| {
            (
                i.zoom_delta(),
                i.smooth_scroll_delta,
                i.modifiers.ctrl,
                i.pointer.hover_pos(),
            )
        });
        let hovered_viewport = ui.rect_contains_pointer(viewport);
        if hovered_viewport {
            // egui converts Ctrl+Scroll Wheel and pinch gestures into `zoom_delta()`
            let wheel_zoom = if (zoom_delta - 1.0).abs() > 0.001 {
                Some(zoom_delta)
            } else if ctrl_down && scroll_delta.y.abs() > 0.1 {
                Some((1.0 + scroll_delta.y * 0.0025).clamp(0.8, 1.25))
            } else {
                None
            };

            if let Some(factor) = wheel_zoom {
                let old_zoom = if self.fit_mode { 1.0 } else { self.zoom_target };
                let new_zoom = (old_zoom * factor).clamp(0.25, 5.0);
                if (new_zoom - old_zoom).abs() > 0.0005 {
                    if let Some(cursor) = hover_pos {
                        let rel = cursor - (viewport.center() + self.pan_offset);
                        self.pan_offset -= rel * (new_zoom / old_zoom - 1.0);
                    }
                    self.fit_mode = false;
                    self.zoom_target = new_zoom;
                    self.last_activity = Instant::now();
                }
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

        if !self.fit_mode && !ui.ctx().egui_wants_keyboard_input() {
            let (pan_dir, dt, shift) = ui.input(|i| {
                let mut dir = Vec2::ZERO;
                if i.key_down(Key::W) || i.key_down(Key::ArrowUp) {
                    dir.y += 1.0;
                }
                if i.key_down(Key::S) || i.key_down(Key::ArrowDown) {
                    dir.y -= 1.0;
                }
                if i.key_down(Key::A) {
                    dir.x += 1.0;
                }
                if i.key_down(Key::D) {
                    dir.x -= 1.0;
                }
                (dir, i.stable_dt.min(0.05), i.modifiers.shift)
            });
            if pan_dir != Vec2::ZERO {
                let speed = if shift { 1600.0 } else { 900.0 };
                self.pan_offset += pan_dir.normalized() * speed * dt;
                ui.ctx().request_repaint();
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
        let target_draw_w = fit_w * if self.fit_mode { 1.0 } else { self.zoom_target };
        let desired_bucket = quantize_width_px(target_draw_w * ppp);
        let animating_zoom = !self.fit_mode && (self.zoom_target - self.zoom).abs() > 0.02;
        if animating_zoom {
            self.cache
                .ensure_page(&self.worker, self.doc_id, page_idx, desired_bucket, true);
        } else {
            self.request_page_and_neighbors(page_idx, desired_bucket);
        }

        let resp = ui.allocate_rect(viewport, Sense::click_and_drag());
        if resp.double_clicked() && self.tool == Tool::Hand {
            self.reset_zoom();
        }
        self.render_page_surface(ui, page_idx, page_rect, desired_bucket);
        self.handle_page_interaction(ui, page_idx, page_rect, &resp, true);
    }

    fn show_continuous(&mut self, ui: &mut Ui) {
        let viewport = ui.available_rect_before_wrap();
        let (zoom_delta, scroll_delta, ctrl_down) =
            ui.input(|i| (i.zoom_delta(), i.smooth_scroll_delta, i.modifiers.ctrl));
        if ui.rect_contains_pointer(viewport) {
            if (zoom_delta - 1.0).abs() > 0.001 {
                self.fit_mode = false;
                self.zoom_target = (self.zoom_target * zoom_delta).clamp(0.25, 4.0);
                self.last_activity = Instant::now();
            } else if ctrl_down && scroll_delta.y.abs() > 0.1 {
                self.fit_mode = false;
                let factor = (1.0 + scroll_delta.y * 0.0025).clamp(0.8, 1.25);
                self.zoom_target = (self.zoom_target * factor).clamp(0.25, 4.0);
            }
        }

        let base_w = (viewport.width() - 32.0).clamp(240.0, 1280.0);
        let page_w = base_w * if self.fit_mode { 1.0 } else { self.zoom };
        let target_page_w = base_w * if self.fit_mode { 1.0 } else { self.zoom_target };
        let gap = 12.0;
        let ppp = ui.ctx().pixels_per_point();
        let desired_bucket = quantize_width_px(target_page_w * ppp);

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
            if !ui.ctx().egui_wants_keyboard_input() {
                let (scroll_dir, dt, shift) = ui.input(|i| {
                    let mut dy = 0.0f32;
                    if i.key_down(Key::W) || i.key_down(Key::ArrowUp) {
                        dy += 1.0;
                    }
                    if i.key_down(Key::S) || i.key_down(Key::ArrowDown) {
                        dy -= 1.0;
                    }
                    (dy, i.stable_dt.min(0.05), i.modifiers.shift)
                });
                if scroll_dir != 0.0 {
                    let speed = if shift { 1800.0 } else { 1000.0 };
                    ui.scroll_with_delta(vec2(0.0, scroll_dir * speed * dt));
                    ui.ctx().request_repaint();
                }
            }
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
        let cols = (avail_w / 210.0).floor().clamp(1.0, 8.0) as usize;
        self.grid_cols = cols;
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

        let mut scroll_area = egui::ScrollArea::vertical()
            .id_salt("fastpdf-grid")
            .auto_shrink([false, false]);
        if self.pending_grid_scroll {
            self.pending_grid_scroll = false;
            let target_row = self.current_page / cols;
            let avail_h = ui.available_height();
            let target_y = (target_row as f32 * (row_h + gap) - avail_h * 0.35).max(0.0);
            scroll_area = scroll_area.vertical_scroll_offset(target_y);
        }

        scroll_area.show_rows(ui, row_h + gap, row_count, |ui, row_range| {
                ui.add_space(56.0);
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
                                CornerRadius::same(10),
                                if is_current || resp.hovered() {
                                    t.secondary.background
                                } else {
                                    t.popover
                                },
                            );
                            if is_current {
                                ui.painter().rect_stroke(
                                    card_rect,
                                    CornerRadius::same(10),
                                    Stroke::new(2.0, t.primary.background),
                                    StrokeKind::Inside,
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
                                    CornerRadius::same(6),
                                );
                            } else {
                                ui.painter()
                                    .rect_filled(img_rect, CornerRadius::same(6), t.muted);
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
                ui.add_space(60.0);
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
            CornerRadius::same(6),
            Color32::from_black_alpha(if self.dark_mode { 95 } else { 26 }),
        );
        painter.rect_filled(page_rect, CornerRadius::same(3), Color32::WHITE);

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
            .filter(|s| s.kind == InkKind::Highlighter)
            .chain(strokes.iter().filter(|s| s.kind == InkKind::Pen))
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
                        (InkKind::Pen, PEN_WIDTH_REL, 255)
                    } else {
                        (InkKind::Highlighter, HIGHLIGHTER_WIDTH_REL, 88)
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
                    self.last_activity = Instant::now();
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
        self.update_hud_visibility(&ctx);
        self.maybe_autosave();

        fastframe_titlebar::window_menu(frame, &ctx);

        self.show_central(ui);
        self.show_seamless_window_and_hud(ui);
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

/// Draws Apple Liquid Glass backdrop, specular upper sheen, ambient shadow, and rim at `idx`.
fn paint_liquid_glass_at(
    ui: &mut Ui,
    idx: egui::layers::ShapeIdx,
    rect: Rect,
    radius: CornerRadius,
    alpha: f32,
    dark: bool,
) {
    let mut shapes = Vec::with_capacity(5);

    // Ambient floating shadow
    shapes.push(Shape::rect_filled(
        rect.translate(vec2(0.0, 6.0)).expand(2.5),
        radius,
        Color32::from_black_alpha(((if dark { 118.0 } else { 32.0 }) * alpha) as u8),
    ));
    shapes.push(Shape::rect_filled(
        rect.translate(vec2(0.0, 2.0)),
        radius,
        Color32::from_black_alpha(((if dark { 88.0 } else { 20.0 }) * alpha) as u8),
    ));

    // Deep obsidian translucent glass body
    let body = if dark {
        Color32::from_rgba_unmultiplied(7, 8, 10, (224.0 * alpha) as u8)
    } else {
        Color32::from_rgba_unmultiplied(248, 249, 252, (206.0 * alpha) as u8)
    };
    shapes.push(Shape::rect_filled(rect, radius, body));

    // Specular upper refraction sheen
    let sheen_rect = Rect::from_min_max(
        rect.min + vec2(2.0, 1.0),
        pos2(rect.right() - 2.0, rect.top() + rect.height() * 0.44),
    );
    let sheen = if dark {
        Color32::from_white_alpha((12.0 * alpha) as u8)
    } else {
        Color32::from_white_alpha((88.0 * alpha) as u8)
    };
    shapes.push(Shape::rect_filled(sheen_rect, radius, sheen));

    // Luminous glass rim
    let rim = if dark {
        Color32::from_white_alpha((38.0 * alpha) as u8)
    } else {
        Color32::from_white_alpha((185.0 * alpha) as u8)
    };
    shapes.push(Shape::rect_stroke(
        rect,
        radius,
        Stroke::new(1.0, rim),
        StrokeKind::Inside,
    ));

    ui.painter().set(idx, Shape::Vec(shapes));
}

fn trim_title(title: &str, max_chars: usize) -> String {
    let mut chars = title.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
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
        InkKind::Highlighter => stroke.color[3].min(88),
        InkKind::Pen => stroke.color[3],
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
