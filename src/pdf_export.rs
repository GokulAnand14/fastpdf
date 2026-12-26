use std::path::Path;

use pdfium_render::prelude::*;

use crate::annotations::{AnnotationDoc, Stroke, StrokeKind, smooth_points};

/// Renders all vector strokes in `doc` directly into a copy of `src_pdf` saved at `dst_pdf`.
/// Returns the number of annotated pages written.
pub fn export_annotated_pdf(
    pdfium: &Pdfium,
    src_pdf: &Path,
    dst_pdf: &Path,
    doc: &AnnotationDoc,
) -> Result<usize, String> {
    let pdf = pdfium
        .load_pdf_from_file(src_pdf, None)
        .map_err(|err| format!("failed to open {}: {err}", src_pdf.display()))?;

    let page_count = pdf.pages().len() as usize;
    let mut annotated_pages = 0usize;

    for (&page_idx, strokes) in &doc.pages {
        if strokes.is_empty() || page_idx >= page_count {
            continue;
        }
        let mut page = pdf
            .pages()
            .get((page_idx as u16).into())
            .map_err(|err| format!("failed to load page {}: {err}", page_idx + 1))?;

        let page_w = page.width().value;
        let page_h = page.height().value;

        // Draw highlighters beneath pen strokes so ink stays crisp over highlights.
        for stroke in strokes
            .iter()
            .filter(|s| s.kind == StrokeKind::Highlighter)
            .chain(strokes.iter().filter(|s| s.kind == StrokeKind::Pen))
        {
            add_stroke_to_page(&pdf, &mut page, stroke, page_w, page_h)?;
        }

        page.regenerate_content()
            .map_err(|err| format!("failed to regenerate page {}: {err}", page_idx + 1))?;
        annotated_pages += 1;
    }

    pdf.save_to_file(dst_pdf)
        .map_err(|err| format!("failed to save {}: {err}", dst_pdf.display()))?;

    Ok(annotated_pages)
}

fn add_stroke_to_page<'a>(
    pdf: &PdfDocument<'a>,
    page: &mut PdfPage<'a>,
    stroke: &Stroke,
    page_w: f32,
    page_h: f32,
) -> Result<(), String> {
    let smoothed = smooth_points(&stroke.points);
    if smoothed.is_empty() {
        return Ok(());
    }

    let alpha = match stroke.kind {
        StrokeKind::Highlighter => stroke.color[3].min(96),
        StrokeKind::Pen => stroke.color[3],
    };
    let color = PdfColor::new(stroke.color[0], stroke.color[1], stroke.color[2], alpha);
    let width = PdfPoints::new((stroke.width_rel * page_w).max(0.5));

    let to_pdf = |pt: crate::annotations::NormPoint| -> (PdfPoints, PdfPoints) {
        (
            PdfPoints::new(pt.x * page_w),
            PdfPoints::new((1.0 - pt.y) * page_h),
        )
    };

    let (x0, y0) = to_pdf(smoothed[0]);
    let mut path = PdfPagePathObject::new(pdf, x0, y0, Some(color), Some(width), None)
        .map_err(|err| format!("failed to create PDF path: {err}"))?;

    let cap = match stroke.kind {
        StrokeKind::Pen => PdfPageObjectLineCap::Round,
        StrokeKind::Highlighter => PdfPageObjectLineCap::Round,
    };
    let _ = path.set_line_cap(cap);
    let _ = path.set_line_join(PdfPageObjectLineJoin::Round);

    if smoothed.len() == 1 {
        path.line_to(PdfPoints::new(x0.value + 0.05), y0)
            .map_err(|err| format!("failed to append dot segment: {err}"))?;
    } else {
        for &pt in &smoothed[1..] {
            let (px, py) = to_pdf(pt);
            path.line_to(px, py)
                .map_err(|err| format!("failed to append path segment: {err}"))?;
        }
    }

    page.objects_mut()
        .add_path_object(path)
        .map_err(|err| format!("failed to attach path to page: {err}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::annotations::{AnnotationStore, NormPoint};

    #[test]
    fn export_writes_vector_strokes_into_new_pdf() {
        let bindings = Pdfium::bind_to_library(Pdfium::pdfium_platform_library_name_at_path("./"))
            .or_else(|_| Pdfium::bind_to_system_library())
            .expect("pdfium.dll available for tests");
        let pdfium = Pdfium::new(bindings);

        let src = std::env::temp_dir().join("fastpdf_test_src.pdf");
        let dst = std::env::temp_dir().join("fastpdf_test_out.pdf");

        let mut new_doc = pdfium.create_new_pdf().expect("create blank pdf");
        new_doc
            .pages_mut()
            .create_page_at_start(PdfPagePaperSize::a4())
            .expect("add page");
        new_doc.save_to_file(&src).expect("save src pdf");

        let mut store = AnnotationStore::default();
        store.add_stroke(
            0,
            Stroke {
                kind: StrokeKind::Highlighter,
                color: [245, 158, 11, 88],
                width_rel: 0.02,
                points: vec![NormPoint::new(0.1, 0.2), NormPoint::new(0.8, 0.2)],
            },
        );
        store.add_stroke(
            0,
            Stroke {
                kind: StrokeKind::Pen,
                color: [239, 68, 68, 255],
                width_rel: 0.003,
                points: vec![NormPoint::new(0.2, 0.4), NormPoint::new(0.5, 0.6)],
            },
        );

        let count = export_annotated_pdf(&pdfium, &src, &dst, &store.doc).expect("export");
        assert_eq!(count, 1);

        let reopened = pdfium.load_pdf_from_file(&dst, None).expect("reopen exported");
        let page = reopened.pages().get(0).expect("get page 0");
        assert!(page.objects().len() >= 2);

        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&dst);
    }
}

