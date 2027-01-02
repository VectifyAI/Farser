//! Python bindings: `farser._farser`, wrapped by the `farser` package.
//!
//! Every function takes the PDF's bytes; the package reads a path into them. Page numbers are
//! 1-indexed on this side, as Python callers see them.

use farser::search::{self, OcrModel, PageText, SearchOptions};
use farser::{ParseOptions, PdfError, PdfType, TextSource};
use pyo3::create_exception;
use pyo3::exceptions::{PyException, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList};

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

create_exception!(
    _farser,
    FarserError,
    PyException,
    "A PDF Farser cannot read."
);

fn raise(error: PdfError) -> PyErr {
    FarserError::new_err(error.to_string())
}

fn model(name: &str) -> PyResult<OcrModel> {
    name.parse().map_err(PyValueError::new_err)
}

/// 1-indexed page numbers to 0-indexed ones.
fn zero_indexed(pages: Vec<u32>) -> PyResult<Vec<u32>> {
    pages
        .into_iter()
        .map(|p| {
            p.checked_sub(1)
                .ok_or_else(|| PyValueError::new_err("pages are numbered from 1"))
        })
        .collect()
}

fn page_dict<'py>(py: Python<'py>, page: &PageText, words: bool) -> PyResult<Bound<'py, PyDict>> {
    let d = PyDict::new(py);
    d.set_item("page", page.page)?;
    d.set_item("width", page.width)?;
    d.set_item("height", page.height)?;
    d.set_item("text", &page.text)?;
    d.set_item("ocr_chars", page.ocr_chars)?;
    if words {
        let list = PyList::empty(py);
        for w in &page.words {
            let wd = PyDict::new(py);
            wd.set_item("text", &w.text)?;
            wd.set_item("x", w.x)?;
            wd.set_item("y", w.y)?;
            wd.set_item("w", w.w)?;
            wd.set_item("h", w.h)?;
            wd.set_item("conf", w.conf)?;
            list.append(wd)?;
        }
        d.set_item("words", list)?;
    }
    Ok(d)
}

fn pages_list<'py>(
    py: Python<'py>,
    pages: &[PageText],
    words: bool,
) -> PyResult<Bound<'py, PyList>> {
    let list = PyList::empty(py);
    for page in pages {
        list.append(page_dict(py, page, words)?)?;
    }
    Ok(list)
}

/// Every page's search text, OCR'ing those without trustworthy text when `ocr` names a model.
#[pyfunction]
#[pyo3(signature = (data, pages=None, password=None, ocr=None, word_boxes=false, ocr_dpi=150.0))]
fn search_text<'py>(
    py: Python<'py>,
    data: &[u8],
    pages: Option<Vec<u32>>,
    password: Option<String>,
    ocr: Option<String>,
    word_boxes: bool,
    ocr_dpi: f32,
) -> PyResult<Bound<'py, PyList>> {
    let mut options = SearchOptions {
        pages: pages.map(zero_indexed).transpose()?,
        word_boxes,
        ocr: ocr.is_some(),
        ocr_dpi,
        ..SearchOptions::default()
    };
    if let Some(name) = &ocr {
        options.ocr_model = model(name)?;
    }
    let read = py
        .detach(|| search::search_text_mem(data, password.as_deref(), &options))
        .map_err(raise)?;
    pages_list(py, &read, word_boxes)
}

/// The document as Markdown, with its headings; pages without trustworthy text are OCR'd
/// when `ocr` names a model.
#[pyfunction]
#[pyo3(signature = (data, password=None, ocr=None, ocr_dpi=150.0))]
fn parse<'py>(
    py: Python<'py>,
    data: &[u8],
    password: Option<String>,
    ocr: Option<String>,
    ocr_dpi: f32,
) -> PyResult<Bound<'py, PyDict>> {
    let mut options = ParseOptions {
        ocr: ocr.is_some(),
        ocr_dpi,
        ..ParseOptions::default()
    };
    if let Some(name) = &ocr {
        options.ocr_model = model(name)?;
    }
    let doc = py
        .detach(|| farser::parse_mem(data, password.as_deref(), &options))
        .map_err(raise)?;
    let headings = PyList::empty(py);
    for heading in &doc.headings {
        let d = PyDict::new(py);
        d.set_item("page", heading.page)?;
        d.set_item("title", &heading.title)?;
        headings.append(d)?;
    }
    let pages = PyList::empty(py);
    for page in &doc.pages {
        let d = PyDict::new(py);
        d.set_item("page", page.page)?;
        d.set_item("markdown", &page.markdown)?;
        d.set_item("needs_ocr", page.needs_ocr)?;
        d.set_item("ocr_reasons", &page.ocr_reasons)?;
        d.set_item(
            "source",
            match page.source {
                TextSource::Native => "native",
                TextSource::Ocr => "ocr",
                TextSource::Both => "both",
            },
        )?;
        pages.append(d)?;
    }
    let d = PyDict::new(py);
    d.set_item("title", &doc.title)?;
    d.set_item("markdown", doc.markdown())?;
    d.set_item("headings", headings)?;
    d.set_item("pages", pages)?;
    Ok(d)
}

/// OCR the given pages, whatever their native text.
#[pyfunction]
#[pyo3(signature = (data, pages, password=None, model="tiny", dpi=150.0, word_boxes=false))]
fn ocr_pages<'py>(
    py: Python<'py>,
    data: &[u8],
    pages: Vec<u32>,
    password: Option<String>,
    model: &str,
    dpi: f32,
    word_boxes: bool,
) -> PyResult<Bound<'py, PyList>> {
    let options = SearchOptions {
        word_boxes,
        ocr_dpi: dpi,
        ocr_model: self::model(model)?,
        ..SearchOptions::default()
    };
    let pages = zero_indexed(pages)?;
    let read = py
        .detach(|| search::ocr_pages_mem(data, password.as_deref(), &pages, &options))
        .map_err(raise)?;
    pages_list(py, &read, word_boxes)
}

fn pdf_type(t: &PdfType) -> &'static str {
    match t {
        PdfType::TextBased => "text_based",
        PdfType::Scanned => "scanned",
        PdfType::ImageBased => "image_based",
        PdfType::Mixed => "mixed",
    }
}

fn detection<'py>(py: Python<'py>, r: &farser::PdfProcessResult) -> PyResult<Bound<'py, PyDict>> {
    let d = PyDict::new(py);
    d.set_item("pdf_type", pdf_type(&r.pdf_type))?;
    d.set_item("page_count", r.page_count)?;
    d.set_item("confidence", r.confidence)?;
    d.set_item("pages_needing_ocr", &r.pages_needing_ocr)?;
    let reasons = PyDict::new(py);
    for page in &r.ocr_reasons_by_page {
        reasons.set_item(page.page, &page.reasons)?;
    }
    d.set_item("ocr_reasons", reasons)?;
    let meta = PyDict::new(py);
    for (key, value) in [
        ("title", &r.title),
        ("author", &r.author),
        ("subject", &r.subject),
        ("keywords", &r.keywords),
        ("creator", &r.creator),
        ("producer", &r.producer),
        ("creation_date", &r.creation_date),
        ("mod_date", &r.mod_date),
    ] {
        if let Some(value) = value {
            meta.set_item(key, value)?;
        }
    }
    d.set_item("metadata", meta)?;
    d.set_item("processing_time_ms", r.processing_time_ms)?;
    Ok(d)
}

/// The document's type and metadata, and which pages need OCR and why.
#[pyfunction]
fn detect<'py>(py: Python<'py>, data: &[u8]) -> PyResult<Bound<'py, PyDict>> {
    let result = py.detach(|| farser::detect_pdf_mem(data)).map_err(raise)?;
    detection(py, &result)
}

/// [`detect`] and every page's native search text, from one read of the document. A page
/// whose text cannot be trusted has none, and says why.
#[pyfunction]
fn detect_and_search<'py>(
    py: Python<'py>,
    data: &[u8],
) -> PyResult<(Bound<'py, PyDict>, Bound<'py, PyList>)> {
    let (detected, pages) = py
        .detach(|| search::detect_and_search_pages_mem(data))
        .map_err(raise)?;
    let list = PyList::empty(py);
    for page in &pages {
        let d = PyDict::new(py);
        d.set_item("page", page.page + 1)?;
        d.set_item("text", &page.text)?;
        d.set_item("needs_ocr", page.needs_ocr)?;
        d.set_item("ocr_reasons", &page.ocr_reasons)?;
        list.append(d)?;
    }
    Ok((detection(py, &detected)?, list))
}

#[pymodule]
fn _farser(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add("FarserError", m.py().get_type::<FarserError>())?;
    m.add("__version__", env!("CARGO_PKG_VERSION"))?;
    m.add_function(wrap_pyfunction!(parse, m)?)?;
    m.add_function(wrap_pyfunction!(search_text, m)?)?;
    m.add_function(wrap_pyfunction!(ocr_pages, m)?)?;
    m.add_function(wrap_pyfunction!(detect, m)?)?;
    m.add_function(wrap_pyfunction!(detect_and_search, m)?)?;
    Ok(())
}
