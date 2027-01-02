//! A PDF as Markdown: every page's text, tables and lists in reading order,
//! with the headings of the whole document in place, and OCR of the pages
//! that have no text to read.
//!
//! ```no_run
//! let pdf = std::fs::read("paper.pdf").unwrap();
//! let doc = farser::parse_mem(&pdf, None, &farser::ParseOptions::default()).unwrap();
//! for heading in &doc.headings {
//!     println!("{} {}", heading.page, heading.title);
//! }
//! println!("{}", doc.markdown());
//! ```
//!
//! The document is read once. Its text runs, as painted, go to the heading
//! detection (`outline`) while the same runs, joined into lines, go
//! to the Markdown layout; then the headings take their places in the
//! Markdown (`markdown::headings`).

use std::collections::BTreeMap;
use std::path::Path;

use lopdf::Document;

use crate::fast::HashMap;
use crate::markdown::{self, headings, MarkdownOptions};
use crate::outline;
use crate::search::OcrModel;
use crate::text_quality::{
    self, analyze_text_quality, detect_encoding_issues, is_cid_garbage, is_garbage_text,
};
use crate::tounicode::FontCMaps;
use crate::types::{ItemType, PdfLine, PdfRect, TextItem};
use crate::{
    add_ocr_reason, detector, extractor, PageItems, PdfError, OCR_REASON_INVISIBLE_TEXT_LAYER,
    OCR_REASON_SCANNED, OCR_REASON_SUSPECTED_GARBLED_TEXT, OCR_REASON_VECTOR_TEXT,
};

/// Switches of [`parse_mem`].
#[derive(Debug, Clone)]
pub struct ParseOptions {
    /// OCR the pages that need it (feature `ocr`; an error without it). Off
    /// by default: such pages keep what native text they have, and say
    /// [`ParsedPage::needs_ocr`].
    pub ocr: bool,
    /// Resolution a page is rendered at for OCR.
    pub ocr_dpi: f32,
    /// Recognition model for OCR.
    pub ocr_model: OcrModel,
}

impl Default for ParseOptions {
    fn default() -> Self {
        ParseOptions {
            ocr: false,
            ocr_dpi: 150.0,
            ocr_model: OcrModel::Small,
        }
    }
}

/// Where a page's Markdown comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextSource {
    /// The PDF's own text.
    Native,
    /// OCR of the rendered page.
    Ocr,
    /// The PDF's own text, with what only OCR could read added.
    Both,
}

/// One page of a [`ParsedDocument`].
#[derive(Debug, Clone)]
pub struct ParsedPage {
    /// 1-indexed page number.
    pub page: u32,
    pub markdown: String,
    /// The page's own text is missing or unreliable, and OCR has not read it.
    pub needs_ocr: bool,
    /// Why the page needed OCR, whether or not it was then read.
    pub ocr_reasons: Vec<String>,
    pub source: TextSource,
}

/// A heading of a [`ParsedDocument`]. Headings have no levels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Heading {
    /// 1-indexed page number.
    pub page: u32,
    pub title: String,
}

/// What [`parse_mem`] returns.
#[derive(Debug, Clone)]
pub struct ParsedDocument {
    /// The document's title as printed on its first page (`#` in the
    /// Markdown), when one is recognized.
    pub title: Option<String>,
    pub pages: Vec<ParsedPage>,
    /// Every heading (`##` in the Markdown), in order.
    pub headings: Vec<Heading>,
}

impl ParsedDocument {
    /// The whole document's Markdown, its pages one after another.
    pub fn markdown(&self) -> String {
        let mut out = String::new();
        for page in &self.pages {
            let text = page.markdown.trim();
            if !text.is_empty() {
                out.push_str(text);
                out.push_str("\n\n");
            }
        }
        out.truncate(out.trim_end().len());
        out.push('\n');
        out
    }
}

/// Parse a PDF file (`password` for an encrypted one).
pub fn parse_file<P: AsRef<Path>>(
    path: P,
    password: Option<&str>,
    options: &ParseOptions,
) -> Result<ParsedDocument, PdfError> {
    crate::validate_pdf_file(&path)?;
    let bytes = crate::read_file(path.as_ref())?;
    parse_mem(&bytes, password, options)
}

/// Parse a PDF held in memory.
pub fn parse_mem(
    buffer: &[u8],
    password: Option<&str>,
    options: &ParseOptions,
) -> Result<ParsedDocument, PdfError> {
    crate::validate_pdf_bytes(buffer)?;
    let (doc, page_count) = crate::load_document_from_mem_with_password(buffer, password)?;
    let (native, ()) = rayon::join(
        || read_native(&doc, page_count),
        // The heading detection's word lists: built once per process.
        outline::driver::warm_tables,
    );
    #[allow(unused_mut)]
    let mut native = native?;
    drop(doc);
    if options.ocr {
        read_missing(buffer, password, options, page_count, &mut native)?;
    }
    Ok(headings::place(native.pages, native.found))
}

/// A document read from its own text, headings not yet in place.
struct Native {
    pages: Vec<ParsedPage>,
    /// Each page's runs, which the headings were found in.
    runs: Vec<PageItems>,
    fonts: outline::reader::DocFonts,
    found: outline::Found,
}

fn read_native(doc: &Document, page_count: u32) -> Result<Native, PdfError> {
    let font_cmaps = FontCMaps::from_doc(doc);
    let (extraction, mut runs) = extractor::extract_with_runs(doc, &font_cmaps)?;
    let ((items, rects, lines), thresholds, gid_pages, _, _) = extraction;
    // Runs as painted have right-to-left text from its last letter; joined
    // into lines it is in reading order.
    for page in &mut runs {
        if outline::reader::has_rtl(page) {
            page.items = items
                .iter()
                .filter(|item| item.page == page.page && matches!(item.item_type, ItemType::Text))
                .cloned()
                .collect();
        }
    }
    let (pages, (fonts, found)) = rayon::join(
        || {
            native_pages(
                doc,
                page_count,
                &items,
                &rects,
                &lines,
                &thresholds,
                &gid_pages,
            )
        },
        || {
            let fonts = outline::reader::DocFonts::from_doc(doc);
            let found = outline::find(&runs, &fonts);
            (fonts, found)
        },
    );
    Ok(Native {
        pages,
        runs,
        fonts,
        found,
    })
}

fn by_page<T>(all: &[T], page: impl Fn(&T) -> u32) -> HashMap<u32, Vec<&T>> {
    let mut pages: HashMap<u32, Vec<&T>> = HashMap::default();
    for one in all {
        pages.entry(page(one)).or_default().push(one);
    }
    pages
}

/// Every page's Markdown from its own text, and whether that text is to be
/// trusted.
fn native_pages(
    doc: &Document,
    page_count: u32,
    items: &[TextItem],
    rects: &[PdfRect],
    lines: &[PdfLine],
    page_thresholds: &HashMap<u32, f32>,
    gid_pages: &crate::fast::HashSet<u32>,
) -> Vec<ParsedPage> {
    use rayon::prelude::*;
    let page_ids: Vec<(u32, lopdf::ObjectId)> = doc.get_pages().into_iter().collect();
    // What needs the whole document: which text is garbled, which items are
    // page numbers, how each page is drawn.
    let ((quality, signals), (filtered, folio_pages, folio_mask)) = rayon::join(
        || {
            rayon::join(
                || analyze_text_quality(items),
                || {
                    page_ids
                        .par_iter()
                        .map(|&(page, id)| (page, detector::page_ocr_signals(doc, id)))
                        .collect::<Vec<_>>()
                },
            )
        },
        || extractor::filter_markdown_page_numbers_with_removed_pages(items.to_vec(), page_count),
    );
    let font_stats = markdown::analysis::calculate_font_stats_from_items(&filtered);
    let mut indices: HashMap<u32, Vec<usize>> = HashMap::default();
    for (index, item) in items.iter().enumerate() {
        indices.entry(item.page).or_default().push(index);
    }
    let rects = by_page(rects, |rect| rect.page);
    let lines = by_page(lines, |line| line.page);

    signals
        .par_iter()
        .map(|&(page, signals)| {
            let (page_items, mask): (Vec<TextItem>, Vec<bool>) = indices
                .get(&page)
                .into_iter()
                .flatten()
                .map(|&index| (items[index].clone(), folio_mask[index]))
                .unzip();
            let garbled = quality.pages_needing_ocr.contains(&page);
            let gid = gid_pages.contains(&page)
                && !text_quality::mostly_readable(
                    page_items
                        .iter()
                        .filter(|item| matches!(item.item_type, ItemType::Text))
                        .map(|item| item.text.as_str()),
                );
            let markdown = if garbled {
                String::new()
            } else {
                let own = |all: Option<&Vec<&PdfRect>>| -> Vec<PdfRect> {
                    all.into_iter().flatten().map(|&one| one.clone()).collect()
                };
                let page_lines: Vec<PdfLine> = lines
                    .get(&page)
                    .into_iter()
                    .flatten()
                    .map(|&line| line.clone())
                    .collect();
                markdown::to_markdown_from_items_with_rects_and_lines(
                    page_items,
                    page_options(Some(font_stats.most_common_size)),
                    &own(rects.get(&page)),
                    &page_lines,
                    markdown::MarkdownDocumentContext {
                        page_thresholds,
                        page_count,
                        prefiltered_page_number_pages: Some(&folio_pages),
                        prefiltered_page_number_mask: Some(&mask),
                    },
                )
            };
            // Markdown's own marks are no part of the text judged.
            let unreadable = |found: bool| {
                found && !text_quality::mostly_readable(markdown.split(['#', '*', '|']))
            };
            let mut reasons = BTreeMap::new();
            for (found, reason) in [
                (
                    signals.has_invisible_text_layer,
                    OCR_REASON_INVISIBLE_TEXT_LAYER,
                ),
                (
                    garbled
                        || unreadable(
                            is_cid_garbage(&markdown) || detect_encoding_issues(&markdown),
                        ),
                    OCR_REASON_SUSPECTED_GARBLED_TEXT,
                ),
                (signals.template_image_needs_ocr, OCR_REASON_SCANNED),
                (signals.has_vector_text, OCR_REASON_VECTOR_TEXT),
            ] {
                if found {
                    add_ocr_reason(&mut reasons, page, reason);
                }
            }
            let ocr_reasons = reasons.remove(&page).unwrap_or_default();
            ParsedPage {
                page,
                needs_ocr: !ocr_reasons.is_empty()
                    || markdown.trim().is_empty()
                    || gid
                    || unreadable(is_garbage_text(&markdown)),
                markdown,
                ocr_reasons,
                source: TextSource::Native,
            }
        })
        .collect()
}

/// How one page is laid out as Markdown.
pub(crate) fn page_options(base_font_size: Option<f32>) -> MarkdownOptions {
    MarkdownOptions {
        base_font_size,
        include_page_numbers: false,
        strip_headers_footers: false,
        ..MarkdownOptions::default()
    }
}

/// OCR the pages that need it, and look for headings again with their lines.
#[cfg(feature = "ocr")]
fn read_missing(
    buffer: &[u8],
    password: Option<&str>,
    options: &ParseOptions,
    page_count: u32,
    native: &mut Native,
) -> Result<(), PdfError> {
    let wanted: Vec<u32> = native
        .pages
        .iter()
        .filter(|page| page.needs_ocr)
        .map(|page| page.page)
        .collect();
    if wanted.is_empty() {
        return Ok(());
    }
    let read = crate::search::ocr::read_pages(
        buffer,
        &wanted,
        password,
        options.ocr_dpi,
        options.ocr_model,
        markdown::ocr::page_lines,
    )
    .map_err(PdfError::Parse)?;
    let mut again = false;
    for (number, lines) in wanted.into_iter().zip(read) {
        let Some(page) = native.pages.iter_mut().find(|page| page.page == number) else {
            continue;
        };
        page.needs_ocr = false;
        let (text, source) = markdown::ocr::choose(&page.markdown, &lines, page_count);
        page.markdown = text;
        page.source = source;
        if source == TextSource::Native {
            continue;
        }
        if let Some(runs) = native.runs.iter_mut().find(|runs| runs.page == number) {
            runs.items = lines.items;
            runs.frame_rotation = crate::PageRotation::Upright;
            again = true;
        }
    }
    if again {
        native.found = outline::find(&native.runs, &native.fonts);
    }
    Ok(())
}

#[cfg(not(feature = "ocr"))]
fn read_missing(
    _: &[u8],
    _: Option<&str>,
    _: &ParseOptions,
    _: u32,
    native: &mut Native,
) -> Result<(), PdfError> {
    let _ = (&native.runs, &native.fonts);
    Err(PdfError::Parse(
        "OCR needs farser's `ocr` feature".to_string(),
    ))
}
