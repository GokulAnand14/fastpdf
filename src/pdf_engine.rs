use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use egui::{ColorImage, TextureHandle, TextureOptions};
use pdfium_render::prelude::*;

use crate::annotations::AnnotationDoc;
use crate::pdf_export::export_annotated_pdf;

/// Width in pixels for thumbnail previews used in the scrubber, filmstrip, and grid.
pub const THUMBNAIL_WIDTH_PX: u32 = 260;
/// Quantization step (in pixels) for high-resolution page renders so smooth zooming avoids thrashing.
pub const RENDER_WIDTH_STEP_PX: u32 = 128;
/// Maximum high-resolution page textures retained in the GPU/RAM LRU cache.
const MAX_CACHED_PAGES: usize = 24;

/// Static metadata for a single PDF page, extracted upfront when opening a document.
#[derive(Clone, Copy, Debug)]
pub struct PageMeta {
    pub width_pt: f32,
    pub height_pt: f32,
}

impl PageMeta {
    #[must_use]
    pub fn aspect(self) -> f32 {
        if self.width_pt > 0.0 {
            self.height_pt / self.width_pt
        } else {
            0.75
        }
    }
}

/// A search match within a document.
#[derive(Clone, Debug)]
pub struct SearchHit {
    pub page: usize,
    pub snippet: String,
    pub count: usize,
}

/// Events emitted by the background PDFium worker back to the UI thread.
pub enum WorkerEvent {
    Opened {
        doc_id: u64,
        path: PathBuf,
        pages: Vec<PageMeta>,
    },
    OpenFailed {
        error: String,
    },
    Rendered {
        doc_id: u64,
        page: usize,
        width_bucket: u32,
        is_thumb: bool,
        image: ColorImage,
    },
    SearchResults {
        doc_id: u64,
        query: String,
        hits: Vec<SearchHit>,
    },
    ExportDone {
        dst: PathBuf,
        annotated_pages: usize,
    },
    ExportFailed {
        error: String,
    },
    FatalError(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Priority {
    Primary = 0,
    Prefetch = 1,
}

#[derive(Clone, Debug)]
struct PageJob {
    doc_id: u64,
    page: usize,
    width_px: u32,
    priority: Priority,
}

struct ExportJob {
    src: PathBuf,
    dst: PathBuf,
    doc: AnnotationDoc,
}

#[derive(Default)]
struct Mailbox {
    shutdown: bool,
    open_request: Option<(u64, PathBuf)>,
    active_doc_id: u64,
    page_jobs: Vec<PageJob>,
    thumb_jobs: VecDeque<(u64, usize)>,
    search_job: Option<(u64, String)>,
    export_job: Option<ExportJob>,
}

/// Handle to the dedicated background PDFium worker thread.
pub struct PdfWorker {
    mailbox: Arc<(Mutex<Mailbox>, Condvar)>,
    events_rx: Receiver<WorkerEvent>,
    join: Option<thread::JoinHandle<()>>,
}

impl PdfWorker {
    pub fn spawn(ctx: egui::Context) -> Self {
        let mailbox = Arc::new((Mutex::new(Mailbox::default()), Condvar::new()));
        let (events_tx, events_rx) = mpsc::channel();
        let mb_clone = Arc::clone(&mailbox);

        let join = thread::Builder::new()
            .name("fastpdf-worker".into())
            .spawn(move || worker_loop(mb_clone, events_tx, ctx))
            .expect("spawn fastpdf worker thread");

        Self {
            mailbox,
            events_rx,
            join: Some(join),
        }
    }

    pub fn open(&self, doc_id: u64, path: PathBuf) {
        let (lock, cv) = &*self.mailbox;
        let mut mb = lock.lock().expect("mailbox lock");
        mb.active_doc_id = doc_id;
        mb.open_request = Some((doc_id, path));
        mb.page_jobs.clear();
        mb.thumb_jobs.clear();
        mb.search_job = None;
        cv.notify_one();
    }

    /// Requests a high-resolution page render (primary or prefetch), coalescing duplicates.
    pub fn request_page(&self, doc_id: u64, page: usize, width_px: u32, is_primary: bool) {
        let priority = if is_primary {
            Priority::Primary
        } else {
            Priority::Prefetch
        };
        let (lock, cv) = &*self.mailbox;
        let mut mb = lock.lock().expect("mailbox lock");
        if mb.active_doc_id != doc_id {
            return;
        }
        // Keep queue tight so fast scrubbing always renders the freshest target first.
        if let Some(existing) = mb
            .page_jobs
            .iter_mut()
            .find(|j| j.doc_id == doc_id && j.page == page && j.width_px == width_px)
        {
            if (priority as u8) < (existing.priority as u8) {
                existing.priority = priority;
            }
            cv.notify_one();
            return;
        }
        if is_primary {
            // Demote older primary jobs so the latest page always wins.
            for j in &mut mb.page_jobs {
                if j.priority == Priority::Primary && j.page != page {
                    j.priority = Priority::Prefetch;
                }
            }
        }
        if mb.page_jobs.len() >= 12
            && let Some(pos) = mb
                .page_jobs
                .iter()
                .position(|j| j.priority == Priority::Prefetch)
            {
                mb.page_jobs.remove(pos);
            }
        mb.page_jobs.push(PageJob {
            doc_id,
            page,
            width_px,
            priority,
        });
        cv.notify_one();
    }

    /// Requests a low-res thumbnail render (LIFO cap keeps scrubber hovers instant).
    pub fn request_thumb(&self, doc_id: u64, page: usize) {
        let (lock, cv) = &*self.mailbox;
        let mut mb = lock.lock().expect("mailbox lock");
        if mb.active_doc_id != doc_id {
            return;
        }
        if mb.thumb_jobs.iter().any(|&(d, p)| d == doc_id && p == page) {
            return;
        }
        if mb.thumb_jobs.len() >= 48 {
            mb.thumb_jobs.pop_front();
        }
        mb.thumb_jobs.push_back((doc_id, page));
        cv.notify_one();
    }

    pub fn search(&self, doc_id: u64, query: String) {
        let (lock, cv) = &*self.mailbox;
        let mut mb = lock.lock().expect("mailbox lock");
        if mb.active_doc_id != doc_id {
            return;
        }
        mb.search_job = Some((doc_id, query));
        cv.notify_one();
    }

    pub fn export(&self, src: PathBuf, dst: PathBuf, doc: AnnotationDoc) {
        let (lock, cv) = &*self.mailbox;
        let mut mb = lock.lock().expect("mailbox lock");
        mb.export_job = Some(ExportJob { src, dst, doc });
        cv.notify_one();
    }

    pub fn drain_events(&self) -> Vec<WorkerEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = self.events_rx.try_recv() {
            out.push(ev);
        }
        out
    }
}

impl Drop for PdfWorker {
    fn drop(&mut self) {
        {
            let (lock, cv) = &*self.mailbox;
            let mut mb = lock.lock().expect("mailbox lock");
            mb.shutdown = true;
            cv.notify_one();
        }
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

enum NextWork {
    Shutdown,
    Open(u64, PathBuf),
    Export(ExportJob),
    Page(PageJob),
    Thumb(u64, usize),
    Search(u64, String),
}

fn pop_next_work(mailbox: &(Mutex<Mailbox>, Condvar)) -> NextWork {
    let (lock, cv) = mailbox;
    let mut mb = lock.lock().expect("mailbox lock");
    loop {
        if mb.shutdown {
            return NextWork::Shutdown;
        }
        if let Some((doc_id, path)) = mb.open_request.take() {
            return NextWork::Open(doc_id, path);
        }
        if let Some(export) = mb.export_job.take() {
            return NextWork::Export(export);
        }
        if let Some(pos) = mb
            .page_jobs
            .iter()
            .rposition(|j| j.priority == Priority::Primary)
        {
            let job = mb.page_jobs.remove(pos);
            return NextWork::Page(job);
        }
        if let Some(job) = mb.page_jobs.pop() {
            return NextWork::Page(job);
        }
        if let Some((doc_id, page)) = mb.thumb_jobs.pop_back() {
            return NextWork::Thumb(doc_id, page);
        }
        if let Some((doc_id, query)) = mb.search_job.take() {
            return NextWork::Search(doc_id, query);
        }
        mb = cv.wait(mb).expect("mailbox condvar wait");
    }
}

fn bind_pdfium() -> Result<Pdfium, String> {
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent() {
            candidates.push(Pdfium::pdfium_platform_library_name_at_path(dir));
        }
    candidates.push(Pdfium::pdfium_platform_library_name_at_path("./"));

    for candidate in candidates {
        if let Ok(bindings) = Pdfium::bind_to_library(&candidate) {
            return Ok(Pdfium::new(bindings));
        }
    }
    Pdfium::bind_to_system_library()
        .map(Pdfium::new)
        .map_err(|err| {
            format!(
                "Could not load pdfium.dll ({err}). Place pdfium.dll next to the executable or in the working directory."
            )
        })
}

fn worker_loop(
    mailbox: Arc<(Mutex<Mailbox>, Condvar)>,
    tx: Sender<WorkerEvent>,
    ctx: egui::Context,
) {
    let pdfium = match bind_pdfium() {
        Ok(p) => p,
        Err(err) => {
            let _ = tx.send(WorkerEvent::FatalError(err));
            ctx.request_repaint();
            return;
        }
    };

    let mut current_doc: Option<(u64, PdfDocument<'_>)> = None;
    let mut text_cache: Vec<Option<String>> = Vec::new();

    loop {
        match pop_next_work(&mailbox) {
            NextWork::Shutdown => break,
            NextWork::Open(doc_id, path) => {
                current_doc = None;
                text_cache.clear();
                match pdfium.load_pdf_from_file(&path, None) {
                    Ok(doc) => {
                        let pages: Vec<PageMeta> = doc
                            .pages()
                            .iter()
                            .map(|p| PageMeta {
                                width_pt: p.width().value,
                                height_pt: p.height().value,
                            })
                            .collect();
                        text_cache = vec![None; pages.len()];
                        current_doc = Some((doc_id, doc));
                        let _ = tx.send(WorkerEvent::Opened {
                            doc_id,
                            path,
                            pages,
                        });
                    }
                    Err(err) => {
                        let _ = tx.send(WorkerEvent::OpenFailed {
                            error: format!("Failed to open {}: {err}", path.display()),
                        });
                    }
                }
                ctx.request_repaint();
            }
            NextWork::Export(job) => {
                let ev = match export_annotated_pdf(&pdfium, &job.src, &job.dst, &job.doc) {
                    Ok(annotated_pages) => WorkerEvent::ExportDone {
                        dst: job.dst,
                        annotated_pages,
                    },
                    Err(error) => WorkerEvent::ExportFailed { error },
                };
                let _ = tx.send(ev);
                ctx.request_repaint();
            }
            NextWork::Page(job) => {
                let Some((cur_id, doc)) = &current_doc else {
                    continue;
                };
                if *cur_id != job.doc_id {
                    continue;
                }
                if let Some(image) = render_page_image(doc, job.page, job.width_px) {
                    let _ = tx.send(WorkerEvent::Rendered {
                        doc_id: job.doc_id,
                        page: job.page,
                        width_bucket: job.width_px,
                        is_thumb: false,
                        image,
                    });
                    ctx.request_repaint();
                }
            }
            NextWork::Thumb(doc_id, page) => {
                let Some((cur_id, doc)) = &current_doc else {
                    continue;
                };
                if *cur_id != doc_id {
                    continue;
                }
                if let Some(image) = render_page_image(doc, page, THUMBNAIL_WIDTH_PX) {
                    let _ = tx.send(WorkerEvent::Rendered {
                        doc_id,
                        page,
                        width_bucket: THUMBNAIL_WIDTH_PX,
                        is_thumb: true,
                        image,
                    });
                    ctx.request_repaint();
                }
            }
            NextWork::Search(doc_id, query) => {
                let Some((cur_id, doc)) = &current_doc else {
                    continue;
                };
                if *cur_id != doc_id {
                    continue;
                }
                let q_lower = query.trim().to_lowercase();
                if q_lower.is_empty() {
                    let _ = tx.send(WorkerEvent::SearchResults {
                        doc_id,
                        query,
                        hits: Vec::new(),
                    });
                    ctx.request_repaint();
                    continue;
                }

                let mut hits = Vec::new();
                let page_count = doc.pages().len() as usize;
                for page_idx in 0..page_count {
                    // Yield immediately if user switched docs or started a newer search.
                    {
                        let (lock, _) = &*mailbox;
                        let mb = lock.lock().expect("mailbox lock");
                        if mb.shutdown || mb.active_doc_id != doc_id || mb.search_job.is_some() {
                            break;
                        }
                    }

                    let text = if let Some(Some(cached)) = text_cache.get(page_idx) {
                        cached.clone()
                    } else {
                        let extracted = doc
                            .pages()
                            .get((page_idx as u16).into())
                            .ok()
                            .and_then(|p| p.text().ok().map(|t| t.all()))
                            .unwrap_or_default();
                        if let Some(slot) = text_cache.get_mut(page_idx) {
                            *slot = Some(extracted.clone());
                        }
                        extracted
                    };

                    let lower = text.to_lowercase();
                    if let Some(first_byte) = lower.find(&q_lower) {
                        let count = lower.matches(&q_lower).count();
                        let snippet = build_snippet(&text, first_byte, q_lower.len());
                        hits.push(SearchHit {
                            page: page_idx,
                            snippet,
                            count,
                        });
                    }
                }
                let _ = tx.send(WorkerEvent::SearchResults {
                    doc_id,
                    query,
                    hits,
                });
                ctx.request_repaint();
            }
        }
    }
}

fn render_page_image(doc: &PdfDocument<'_>, page_idx: usize, width_px: u32) -> Option<ColorImage> {
    let page = doc.pages().get((page_idx as u16).into()).ok()?;
    let target_w = width_px.clamp(64, 4096) as i32;
    let config = PdfRenderConfig::new()
        .set_target_width(target_w)
        .set_maximum_height(4096)
        .set_reverse_byte_order(true);
    let bitmap = page.render_with_config(&config).ok()?;
    let w = bitmap.width() as usize;
    let h = bitmap.height() as usize;
    if w == 0 || h == 0 {
        return None;
    }

    let rgba = match bitmap.format().unwrap_or(PdfBitmapFormat::BGRA) {
        PdfBitmapFormat::Gray => {
            let gray = bitmap.as_rgba_bytes();
            let mut out = Vec::with_capacity(w * h * 4);
            for g in gray {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            out
        }
        _ => bitmap.as_rgba_bytes(),
    };

    if rgba.len() < w * h * 4 {
        return None;
    }
    Some(ColorImage::from_rgba_unmultiplied([w, h], &rgba[..w * h * 4]))
}

fn build_snippet(text: &str, match_byte: usize, match_len: usize) -> String {
    let start_target = match_byte.saturating_sub(36);
    let end_target = (match_byte + match_len + 48).min(text.len());
    let mut start = start_target;
    while start > 0 && !text.is_char_boundary(start) {
        start -= 1;
    }
    let mut end = end_target;
    while end < text.len() && !text.is_char_boundary(end) {
        end += 1;
    }
    let slice = text[start..end].replace(['\r', '\n'], " ");
    let trimmed = slice.split_whitespace().collect::<Vec<_>>().join(" ");
    if start > 0 {
        format!("...{trimmed}...")
    } else {
        trimmed
    }
}

/// Quantizes desired pixel width so smooth zooming shares crisp texture buckets.
#[must_use]
pub fn quantize_width_px(desired_px: f32) -> u32 {
    let clamped = desired_px.clamp(256.0, 3840.0);
    let steps = (clamped / RENDER_WIDTH_STEP_PX as f32).ceil() as u32;
    (steps * RENDER_WIDTH_STEP_PX).clamp(256, 3840)
}

/// Two-tier UI texture cache: persistent page thumbnails + bounded high-res page LRU.
#[derive(Default)]
pub struct PageTextureCache {
    thumbnails: HashMap<usize, TextureHandle>,
    pages: HashMap<(usize, u32), (TextureHandle, u64)>,
    pending_pages: HashMap<(usize, u32), u64>,
    pending_thumbs: HashMap<usize, u64>,
    tick: u64,
}

impl PageTextureCache {
    pub fn clear(&mut self) {
        self.thumbnails.clear();
        self.pages.clear();
        self.pending_pages.clear();
        self.pending_thumbs.clear();
        self.tick = 0;
    }

    pub fn insert_rendered(
        &mut self,
        ctx: &egui::Context,
        page: usize,
        width_bucket: u32,
        is_thumb: bool,
        image: ColorImage,
    ) {
        self.tick += 1;
        if is_thumb {
            self.pending_thumbs.remove(&page);
            let tex = ctx.load_texture(
                format!("thumb-{page}"),
                image,
                TextureOptions::LINEAR,
            );
            self.thumbnails.insert(page, tex);
        } else {
            self.pending_pages.remove(&(page, width_bucket));
            let tex = ctx.load_texture(
                format!("page-{page}-{width_bucket}"),
                image,
                TextureOptions::LINEAR,
            );
            self.pages.insert((page, width_bucket), (tex, self.tick));
            self.evict_if_needed();
        }
    }

    fn evict_if_needed(&mut self) {
        while self.pages.len() > MAX_CACHED_PAGES {
            let Some(oldest_key) = self
                .pages
                .iter()
                .min_by_key(|(_, (_, last_used))| *last_used)
                .map(|(k, _)| *k)
            else {
                break;
            };
            self.pages.remove(&oldest_key);
        }
    }

    /// Returns the best available texture for `page` at `width_bucket` (exact, other high-res, or thumb),
    /// plus whether the exact `width_bucket` is already satisfied.
    pub fn best_for_page(
        &mut self,
        page: usize,
        width_bucket: u32,
    ) -> (Option<&TextureHandle>, bool) {
        self.tick += 1;
        if self.pages.contains_key(&(page, width_bucket)) {
            if let Some(entry) = self.pages.get_mut(&(page, width_bucket)) {
                entry.1 = self.tick;
            }
            let tex = self.pages.get(&(page, width_bucket)).map(|(t, _)| t);
            return (tex, true);
        }

        // Fall back to any cached high-res bucket for this page (closest width first).
        let fallback_key = self
            .pages
            .keys()
            .filter(|(p, _)| *p == page)
            .min_by_key(|(_, w)| w.abs_diff(width_bucket))
            .copied();
        if let Some(key) = fallback_key {
            let tex = self.pages.get(&key).map(|(t, _)| t);
            return (tex, false);
        }

        // Fall back to thumbnail while high-res renders.
        (self.thumbnails.get(&page), false)
    }

    #[must_use]
    pub fn thumbnail(&self, page: usize) -> Option<&TextureHandle> {
        self.thumbnails.get(&page)
    }

    /// Requests a high-res page if not already cached or recently requested.
    pub fn ensure_page(
        &mut self,
        worker: &PdfWorker,
        doc_id: u64,
        page: usize,
        width_bucket: u32,
        is_primary: bool,
    ) {
        if self.pages.contains_key(&(page, width_bucket)) {
            return;
        }
        self.tick += 1;
        if let Some(&req_tick) = self.pending_pages.get(&(page, width_bucket))
            && self.tick - req_tick < 120 {
                return;
            }
        self.pending_pages.insert((page, width_bucket), self.tick);
        worker.request_page(doc_id, page, width_bucket, is_primary);
    }

    /// Requests a thumbnail if not already cached or recently requested.
    pub fn ensure_thumb(&mut self, worker: &PdfWorker, doc_id: u64, page: usize) {
        if self.thumbnails.contains_key(&page) {
            return;
        }
        self.tick += 1;
        if let Some(&req_tick) = self.pending_thumbs.get(&page)
            && self.tick - req_tick < 180 {
                return;
            }
        self.pending_thumbs.insert(page, self.tick);
        worker.request_thumb(doc_id, page);
    }
}
