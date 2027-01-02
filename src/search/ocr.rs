//! Selective OCR for the search path (feature `ocr`): pages whose native text
//! is missing are rendered with PDFium and read with the crate's PP-OCR engine.
//! Each recognised line becomes an [`Item`] in the rendered page's frame (top-left
//! origin, y down, PDF points), which is the frame [`super::order`] reads.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use super::{Item, OcrModel, Page};
use crate::vision::{
    OarOcrEngine, OcrMode, OcrOptions, OcrPage, PageRenderer, PdfiumRenderer, RenderOptions,
    RenderPixelFormat, RenderedPage, PP_OCR_V6_SMALL, PP_OCR_V6_TINY,
};

fn renderer() -> Result<&'static PdfiumRenderer, String> {
    static RENDERER: OnceLock<Result<PdfiumRenderer, String>> = OnceLock::new();
    RENDERER
        .get_or_init(|| PdfiumRenderer::load().map_err(|e| format!("PDFium: {e}")))
        .as_ref()
        .map_err(Clone::clone)
}

fn engine(options: &OcrOptions, model: OcrModel) -> Result<Arc<OarOcrEngine>, String> {
    let manifest = match model {
        OcrModel::Small => &PP_OCR_V6_SMALL,
        OcrModel::Tiny => &PP_OCR_V6_TINY,
    };
    crate::vision::pipeline::cached_ocr_engine(options, manifest)
        .map_err(|e| format!("OCR engine: {e}"))
}

/// OCR the 1-indexed `pages` of the PDF in `bytes` at `dpi`.
///
/// Page by page: a thread takes an idle engine worker, renders one page, reads
/// it, drops the bitmap and gives the worker back. However many documents call
/// at once, the pages rendered and not yet read are at most the engine's
/// workers, and every worker stays busy while any page waits. The threads are
/// plain ones, so a caller's rayon worker waiting here takes up no other work.
pub(crate) fn ocr_pages(
    bytes: &[u8],
    pages: &[u32],
    password: Option<&str>,
    dpi: f32,
    model: OcrModel,
) -> Result<Vec<Page>, String> {
    read_pages(bytes, pages, password, dpi, model, to_page)
}

/// [`ocr_pages`], with `take` making what it likes of each page's lines while
/// the page's bitmap is still there.
pub(crate) fn read_pages<T: Send>(
    bytes: &[u8],
    pages: &[u32],
    password: Option<&str>,
    dpi: f32,
    model: OcrModel,
    take: impl Fn(&RenderedPage, OcrPage) -> T + Sync,
) -> Result<Vec<T>, String> {
    let ocr_options = OcrOptions::new().mode(OcrMode::Force);
    let engine = engine(&ocr_options, model)?;
    let renderer = renderer()?;
    let render = RenderOptions::new()
        .dpi(dpi)
        .pixel_format(RenderPixelFormat::Rgb8);
    let read: Vec<Mutex<Option<Result<T, String>>>> =
        pages.iter().map(|_| Mutex::new(None)).collect();
    let next = AtomicUsize::new(0);
    let threads = pages.len().min(engine.worker_count()).max(1);
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some(&page) = pages.get(i) else { break };
                let worker = engine.take_worker();
                let result = read_page(
                    renderer,
                    &engine,
                    worker,
                    bytes,
                    page,
                    password,
                    &render,
                    &ocr_options,
                    &take,
                );
                engine.return_worker(worker);
                *read[i].lock().unwrap_or_else(|e| e.into_inner()) = Some(result);
            });
        }
    });
    read.into_iter()
        .map(|slot| {
            slot.into_inner()
                .unwrap_or_else(|e| e.into_inner())
                .unwrap_or_else(|| Err("OCR thread panicked".to_string()))
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn read_page<T>(
    renderer: &PdfiumRenderer,
    engine: &OarOcrEngine,
    worker: usize,
    bytes: &[u8],
    page: u32,
    password: Option<&str>,
    render: &RenderOptions,
    ocr_options: &OcrOptions,
    take: &impl Fn(&RenderedPage, OcrPage) -> T,
) -> Result<T, String> {
    let rendered = renderer
        .render_pages(bytes, &[page], password, render)
        .map_err(|e| format!("OCR render: {e}"))?
        .pop()
        .ok_or_else(|| format!("OCR render: page {page} missing"))?;
    let ocr = if is_blank(&rendered) {
        engine.nothing_read(page)
    } else {
        engine
            .recognize_with(&rendered, ocr_options, worker)
            .map_err(|e| format!("OCR: {e}"))?
    };
    Ok(take(&rendered, ocr))
}

/// Whether the page is one flat colour, as a page left blank is.
fn is_blank(rendered: &RenderedPage) -> bool {
    let depth = rendered.format().bytes_per_pixel();
    let width = rendered.width() as usize * depth;
    let pixels = rendered.pixels();
    let Some(first) = pixels.get(..depth) else {
        return true;
    };
    pixels.chunks(rendered.stride()).all(|row| {
        row[..width.min(row.len())]
            .chunks_exact(depth)
            .all(|pixel| pixel.iter().zip(first).all(|(a, b)| a.abs_diff(*b) <= 3))
    })
}

/// One page's OCR lines as items in the rendered page's frame.
fn to_page(rendered: &RenderedPage, ocr: OcrPage) -> Page {
    let r = rendered;
    let (sx, sy) = (
        r.page_width() / r.width().max(1) as f32,
        r.page_height() / r.height().max(1) as f32,
    );
    let items = ocr
        .spans
        .into_iter()
        .filter(|s| !s.text.trim().is_empty())
        .map(|s| {
            let xs = s.polygon.points.map(|p| p.x);
            let ys = s.polygon.points.map(|p| p.y);
            let (x0, x1) = (
                xs.iter().cloned().fold(f32::MAX, f32::min),
                xs.iter().cloned().fold(f32::MIN, f32::max),
            );
            let (y0, y1) = (
                ys.iter().cloned().fold(f32::MAX, f32::min),
                ys.iter().cloned().fold(f32::MIN, f32::max),
            );
            let rotation = s.orientation_degrees.unwrap_or(0.0);
            let across = if (rotation - 90.0).abs() < 45.0 || (rotation - 270.0).abs() < 45.0 {
                (x1 - x0) * sx
            } else {
                (y1 - y0) * sy
            };
            Item {
                text: s.text,
                x: x0 * sx,
                y: y0 * sy,
                width: (x1 - x0) * sx,
                height: (y1 - y0) * sy,
                rotation,
                font_size: Some(across.max(1.0)),
                confidence: Some(s.confidence),
                ..Item::default()
            }
        })
        .collect();
    Page {
        page_number: r.page() as usize,
        page_width: r.page_width(),
        page_height: r.page_height(),
        text_items: items,
    }
}
