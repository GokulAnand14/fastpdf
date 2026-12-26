use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Current on-disk sidecar schema version.
pub const SCHEMA_VERSION: u32 = 1;

/// Normalized coordinate on a page (`0.0..=1.0`, origin at top-left).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct NormPoint {
    pub x: f32,
    pub y: f32,
}

impl NormPoint {
    #[must_use]
    pub const fn new(x: f32, y: f32) -> Self {
        Self { x, y }
    }

    #[must_use]
    pub fn clamped(self) -> Self {
        Self {
            x: self.x.clamp(0.0, 1.0),
            y: self.y.clamp(0.0, 1.0),
        }
    }

    #[must_use]
    pub fn dist_sq(self, other: Self) -> f32 {
        let dx = self.x - other.x;
        let dy = self.y - other.y;
        dx * dx + dy * dy
    }
}

/// Kind of freehand annotation stroke.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StrokeKind {
    Pen,
    Highlighter,
}

/// A single freehand stroke in normalized page coordinates.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Stroke {
    pub kind: StrokeKind,
    /// RGBA color (`a` ignored/overridden cleanly for display if needed, stored explicitly for export).
    pub color: [u8; 4],
    /// Stroke width as a fraction of page width (e.g. `0.0025` for pen, `0.018` for highlighter).
    pub width_rel: f32,
    pub points: Vec<NormPoint>,
}

impl Stroke {
    /// Appends a point if it moved far enough from the last point to avoid redundant samples.
    pub fn push_decimated(&mut self, pt: NormPoint, min_dist_sq: f32) {
        let pt = pt.clamped();
        match self.points.last() {
            Some(last) if last.dist_sq(pt) < min_dist_sq => {}
            _ => self.points.push(pt),
        }
    }

    /// Returns true if `query` (in normalized space, `aspect = height / width`) is within `radius_x`
    /// of any segment of this stroke.
    #[must_use]
    pub fn hits_point(&self, query: NormPoint, radius_x: f32, aspect: f32) -> bool {
        if self.points.is_empty() {
            return false;
        }
        let effective_r = radius_x + self.width_rel * 0.5;
        let r_sq = effective_r * effective_r;

        if self.points.len() == 1 {
            let p = self.points[0];
            let dx = query.x - p.x;
            let dy = (query.y - p.y) * aspect;
            return dx * dx + dy * dy <= r_sq;
        }

        for win in self.points.windows(2) {
            if dist_sq_segment_aspect(query, win[0], win[1], aspect) <= r_sq {
                return true;
            }
        }
        false
    }
}

/// Squared distance in normalized-width units (scaling Y by `aspect = height / width`).
#[must_use]
pub fn dist_sq_segment_aspect(p: NormPoint, a: NormPoint, b: NormPoint, aspect: f32) -> f32 {
    let ax = a.x;
    let ay = a.y * aspect;
    let bx = b.x;
    let by = b.y * aspect;
    let px = p.x;
    let py = p.y * aspect;

    let abx = bx - ax;
    let aby = by - ay;
    let len_sq = abx * abx + aby * aby;
    if len_sq <= 1e-12 {
        let dx = px - ax;
        let dy = py - ay;
        return dx * dx + dy * dy;
    }
    let t = (((px - ax) * abx + (py - ay) * aby) / len_sq).clamp(0.0, 1.0);
    let cx = ax + t * abx;
    let cy = ay + t * aby;
    let dx = px - cx;
    let dy = py - cy;
    dx * dx + dy * dy
}

/// Generates smoothed points along a stroke using quadratic midpoint subdivision.
/// Returns at least 1 point if input is non-empty.
#[must_use]
pub fn smooth_points(points: &[NormPoint]) -> Vec<NormPoint> {
    if points.len() <= 2 {
        return points.to_vec();
    }
    let mut out = Vec::with_capacity(points.len() * 3);
    out.push(points[0]);

    for i in 0..points.len() - 2 {
        let p0 = points[i];
        let p1 = points[i + 1];
        let p2 = points[i + 2];
        let start = if i == 0 {
            p0
        } else {
            NormPoint::new((p0.x + p1.x) * 0.5, (p0.y + p1.y) * 0.5)
        };
        let end = NormPoint::new((p1.x + p2.x) * 0.5, (p1.y + p2.y) * 0.5);

        // Quadratic Bezier from `start` with control `p1` to `end` in 3 sub-segments.
        for step in 1..=3 {
            let t = step as f32 / 3.0;
            let u = 1.0 - t;
            let x = u * u * start.x + 2.0 * u * t * p1.x + t * t * end.x;
            let y = u * u * start.y + 2.0 * u * t * p1.y + t * t * end.y;
            out.push(NormPoint::new(x, y));
        }
    }
    if let Some(&last) = points.last() {
        out.push(last);
    }
    out
}

/// Serializable annotation document saved in `<pdf>.fastpdf.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AnnotationDoc {
    pub version: u32,
    pub last_page: usize,
    /// 0-indexed page number -> strokes in draw order.
    pub pages: BTreeMap<usize, Vec<Stroke>>,
}

impl Default for AnnotationDoc {
    fn default() -> Self {
        Self {
            version: SCHEMA_VERSION,
            last_page: 0,
            pages: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Debug)]
enum HistoryOp {
    AddStroke {
        page: usize,
        stroke: Stroke,
    },
    EraseStrokes {
        page: usize,
        /// `(original_index, stroke)` sorted ascending by `original_index`.
        removed: Vec<(usize, Stroke)>,
    },
    ClearPage {
        page: usize,
        removed: Vec<Stroke>,
    },
}

/// Runtime annotation state with undo/redo and dirty tracking.
#[derive(Debug, Default)]
pub struct AnnotationStore {
    pub doc: AnnotationDoc,
    undo_stack: Vec<HistoryOp>,
    redo_stack: Vec<HistoryOp>,
    pub dirty: bool,
}

impl AnnotationStore {
    #[must_use]
    pub fn from_doc(doc: AnnotationDoc) -> Self {
        Self {
            doc,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            dirty: false,
        }
    }

    /// Loads sidecar JSON if present, or returns an empty store on missing file.
    pub fn load_for_pdf(pdf_path: &Path) -> Result<Self, String> {
        let sidecar = sidecar_path(pdf_path);
        if !sidecar.exists() {
            return Ok(Self::default());
        }
        let bytes = std::fs::read(&sidecar)
            .map_err(|err| format!("failed to read {}: {err}", sidecar.display()))?;
        let doc: AnnotationDoc = serde_json::from_slice(&bytes)
            .map_err(|err| format!("failed to parse {}: {err}", sidecar.display()))?;
        Ok(Self::from_doc(doc))
    }

    /// Serializes the current annotation document to pretty/compact JSON bytes.
    pub fn to_json_bytes(&self) -> Result<Vec<u8>, String> {
        serde_json::to_vec(&self.doc).map_err(|err| format!("failed to serialize annotations: {err}"))
    }

    #[must_use]
    pub fn page_strokes(&self, page: usize) -> &[Stroke] {
        self.doc.pages.get(&page).map_or(&[], Vec::as_slice)
    }

    #[must_use]
    pub fn has_annotations(&self, page: usize) -> bool {
        self.doc
            .pages
            .get(&page)
            .is_some_and(|strokes| !strokes.is_empty())
    }

    #[must_use]
    pub fn total_stroke_count(&self) -> usize {
        self.doc.pages.values().map(Vec::len).sum()
    }

    #[must_use]
    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    pub fn add_stroke(&mut self, page: usize, stroke: Stroke) {
        if stroke.points.is_empty() {
            return;
        }
        self.doc
            .pages
            .entry(page)
            .or_default()
            .push(stroke.clone());
        self.undo_stack.push(HistoryOp::AddStroke { page, stroke });
        self.redo_stack.clear();
        self.dirty = true;
    }

    /// Erases any strokes on `page` hit by `query` and records a single undo entry.
    /// Returns true if at least one stroke was removed.
    pub fn erase_at(&mut self, page: usize, query: NormPoint, radius_x: f32, aspect: f32) -> bool {
        let Some(strokes) = self.doc.pages.get_mut(&page) else {
            return false;
        };
        let mut removed = Vec::new();
        let mut kept = Vec::with_capacity(strokes.len());
        for (idx, stroke) in strokes.drain(..).enumerate() {
            if stroke.hits_point(query, radius_x, aspect) {
                removed.push((idx, stroke));
            } else {
                kept.push(stroke);
            }
        }
        *strokes = kept;
        if strokes.is_empty() {
            self.doc.pages.remove(&page);
        }
        if removed.is_empty() {
            return false;
        }
        self.undo_stack
            .push(HistoryOp::EraseStrokes { page, removed });
        self.redo_stack.clear();
        self.dirty = true;
        true
    }

    pub fn clear_page(&mut self, page: usize) -> bool {
        let Some(removed) = self.doc.pages.remove(&page) else {
            return false;
        };
        if removed.is_empty() {
            return false;
        }
        self.undo_stack
            .push(HistoryOp::ClearPage { page, removed });
        self.redo_stack.clear();
        self.dirty = true;
        true
    }

    /// Undoes the last operation, returning the affected page index.
    pub fn undo(&mut self) -> Option<usize> {
        let op = self.undo_stack.pop()?;
        let page = match op {
            HistoryOp::AddStroke { page, stroke } => {
                if let Some(strokes) = self.doc.pages.get_mut(&page) {
                    strokes.pop();
                    if strokes.is_empty() {
                        self.doc.pages.remove(&page);
                    }
                }
                self.redo_stack.push(HistoryOp::AddStroke { page, stroke });
                page
            }
            HistoryOp::EraseStrokes { page, removed } => {
                let strokes = self.doc.pages.entry(page).or_default();
                for (idx, stroke) in &removed {
                    let insert_at = (*idx).min(strokes.len());
                    strokes.insert(insert_at, stroke.clone());
                }
                self.redo_stack
                    .push(HistoryOp::EraseStrokes { page, removed });
                page
            }
            HistoryOp::ClearPage { page, removed } => {
                self.doc.pages.insert(page, removed.clone());
                self.redo_stack
                    .push(HistoryOp::ClearPage { page, removed });
                page
            }
        };
        self.dirty = true;
        Some(page)
    }

    /// Redoes the last undone operation, returning the affected page index.
    pub fn redo(&mut self) -> Option<usize> {
        let op = self.redo_stack.pop()?;
        let page = match op {
            HistoryOp::AddStroke { page, stroke } => {
                self.doc
                    .pages
                    .entry(page)
                    .or_default()
                    .push(stroke.clone());
                self.undo_stack.push(HistoryOp::AddStroke { page, stroke });
                page
            }
            HistoryOp::EraseStrokes { page, removed } => {
                if let Some(strokes) = self.doc.pages.get_mut(&page) {
                    for (idx, _) in removed.iter().rev() {
                        if *idx < strokes.len() {
                            strokes.remove(*idx);
                        }
                    }
                    if strokes.is_empty() {
                        self.doc.pages.remove(&page);
                    }
                }
                self.undo_stack
                    .push(HistoryOp::EraseStrokes { page, removed });
                page
            }
            HistoryOp::ClearPage { page, removed } => {
                self.doc.pages.remove(&page);
                self.undo_stack
                    .push(HistoryOp::ClearPage { page, removed });
                page
            }
        };
        self.dirty = true;
        Some(page)
    }
}

/// Returns the deterministic sidecar path `<pdf>.fastpdf.json`.
#[must_use]
pub fn sidecar_path(pdf_path: &Path) -> PathBuf {
    let mut os = pdf_path.as_os_str().to_os_string();
    os.push(".fastpdf.json");
    PathBuf::from(os)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_stroke(kind: StrokeKind, y: f32) -> Stroke {
        Stroke {
            kind,
            color: [239, 68, 68, 255],
            width_rel: 0.003,
            points: vec![
                NormPoint::new(0.1, y),
                NormPoint::new(0.5, y),
                NormPoint::new(0.9, y),
            ],
        }
    }

    #[test]
    fn undo_redo_add_erase_and_clear_roundtrip() {
        let mut store = AnnotationStore::default();
        let s1 = sample_stroke(StrokeKind::Pen, 0.2);
        let s2 = sample_stroke(StrokeKind::Highlighter, 0.6);

        store.add_stroke(0, s1.clone());
        store.add_stroke(0, s2.clone());
        assert_eq!(store.page_strokes(0).len(), 2);

        // Erase only s1 near y = 0.2
        assert!(store.erase_at(0, NormPoint::new(0.5, 0.205), 0.02, 0.5625));
        assert_eq!(store.page_strokes(0), std::slice::from_ref(&s2));

        // Undo erase restores s1 at index 0
        assert_eq!(store.undo(), Some(0));
        assert_eq!(store.page_strokes(0), &[s1.clone(), s2.clone()]);

        // Redo erase removes s1 again
        assert_eq!(store.redo(), Some(0));
        assert_eq!(store.page_strokes(0), std::slice::from_ref(&s2));

        // Clear page & undo
        assert!(store.clear_page(0));
        assert!(!store.has_annotations(0));
        assert_eq!(store.undo(), Some(0));
        assert_eq!(store.page_strokes(0), &[s2]);
    }

    #[test]
    fn json_serialization_roundtrip_preserves_strokes() {
        let mut store = AnnotationStore::default();
        store.doc.last_page = 42;
        store.add_stroke(42, sample_stroke(StrokeKind::Pen, 0.35));

        let json = store.to_json_bytes().expect("serialize");
        let parsed: AnnotationDoc = serde_json::from_slice(&json).expect("deserialize");
        assert_eq!(parsed, store.doc);
    }

    #[test]
    fn smooth_points_preserves_endpoints() {
        let pts = vec![
            NormPoint::new(0.0, 0.0),
            NormPoint::new(0.2, 0.5),
            NormPoint::new(0.6, 0.2),
            NormPoint::new(1.0, 0.8),
        ];
        let smoothed = smooth_points(&pts);
        assert!(smoothed.len() > pts.len());
        assert_eq!(smoothed.first().copied(), Some(pts[0]));
        assert_eq!(smoothed.last().copied(), Some(pts[3]));
    }
}
