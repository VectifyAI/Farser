//! The headings of a PDF, from its layout statistics, without a model and
//! without the PDF's bookmarks: a flat list, page by page. This is PageIndex
//! Lite's outline algorithm, a port of `pageindex.flash`, whose module names
//! it keeps; [`reader`] makes its input from the extractor's text runs.
#![allow(clippy::all, dead_code)]

mod blocks;
mod classification;
mod clustering;
mod columns;
pub(crate) mod driver;
mod hash;
mod heading_detection;
mod input;
mod labels;
mod model;
mod outline_assembly;
mod phases;
mod py;
pub(crate) mod reader;
mod stats;
mod title;
mod tokens;
mod unicode;

/// What [`find`] found.
pub(crate) struct Found {
    pub(crate) title: Option<String>,
    /// Each heading's 1-indexed page and text, in order.
    pub(crate) headings: Vec<(u32, String)>,
}

/// The title and headings of a document, from each page's text runs.
pub(crate) fn find(pages: &[crate::PageItems], fonts: &reader::DocFonts) -> Found {
    let input = reader::doc_input(pages, fonts, reader::SpanOptions::default());
    let found = driver::extract_toc_with(&input, driver::Threads(0));
    Found {
        title: found.doc_title,
        headings: found
            .structure
            .iter()
            .filter_map(|entry| {
                let page = u32::try_from(entry["start_index"].as_u64()?).ok()?;
                Some((page, entry["title"].as_str()?.to_string()))
            })
            .collect(),
    }
}
