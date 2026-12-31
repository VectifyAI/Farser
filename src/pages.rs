//! `read_pages`: every page's text runs with their position, font and style,
//! one page at a time, for a caller that works on a page's layout itself.

use crate::extractor::{self, PageBox, TextExtractionOptions};
use crate::tounicode::FontCMaps;
use crate::types::{ItemType, TextItem};
use crate::{PageRotation, PdfError};
use lopdf::Document;

/// One page's text, as [`read_pages`] returns it.
///
/// Coordinates are raw PDF user space: origin bottom-left, `y` up, units in
/// points, and neither the page box's origin nor `/Rotate` applied. An item's
/// `y` is its baseline and `height` its font size.
#[derive(Debug, Clone)]
pub struct PageItems {
    /// 1-based page number.
    pub page: u32,
    /// The visible page box (`CropBox ∩ MediaBox`, inherited) in raw user
    /// space, `/Rotate` not applied; `PageBox::LETTER` when the page has none.
    pub page_box: PageBox,
    /// Whether the page declared a box at all (`page_box` is Letter if not).
    pub page_box_declared: bool,
    /// The page's inheritable `/Rotate`, in degrees clockwise: 0, 90, 180 or 270.
    pub rotate: u16,
    /// How the extractor turned the page's frame for predominantly vertical
    /// text; `Upright` for nearly every page.
    pub frame_rotation: PageRotation,
    /// The page's text runs. In paint (content-stream) order unless
    /// [`ReadOptions::merge_lines`]: one item per shown string, or per
    /// TJ-array piece the extractor split at a wide gap, Form XObject text
    /// inline where the form is painted. Only `ItemType::Text` items: no
    /// image placeholders, links or form fields.
    pub items: Vec<TextItem>,
}

impl PageItems {
    /// Take a turned page (`frame_rotation != Upright`) back to plain user
    /// space: boxes un-turned and `rotation` re-based to the page's `+x`
    /// axis. A no-op on an upright page.
    pub fn unturn(&mut self) {
        let turn = self.frame_rotation;
        if turn == PageRotation::Upright {
            return;
        }
        for item in &mut self.items {
            turn.unrotate_box(&mut item.x, &mut item.y, &mut item.width, &mut item.height);
            item.rotation = (item.rotation - turn.baseline_rebase_degrees()).rem_euclid(360.0);
        }
        self.frame_rotation = PageRotation::Upright;
    }
}

/// Switches of [`read_pages`], all off by default.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReadOptions {
    /// Read style from the font descriptor and name only, never parsing an
    /// embedded font program for it: faster, but bold, italic and weight
    /// miss what only the program says.
    pub lean: bool,
    /// Return the extractor's merged line items (adjacent runs joined, word
    /// spaces inserted, lines ordered top to bottom) instead of the runs as
    /// painted.
    pub merge_lines: bool,
    /// Keep invisible (`Tr 3`) text, e.g. an OCR layer.
    pub include_invisible: bool,
    /// End a run's box at its last painted glyph, as PDFium's char boxes do,
    /// not past the positioning that follows its last string: `[(IN) 562] TJ`
    /// is then 6.3 pt wide, not 1.8. The spaces a run starts and ends with
    /// are no painted glyphs: its box leaves them out. For the runs as
    /// painted: `merge_lines` joins runs by their advances, and these boxes
    /// leave a gap at every space.
    pub painted_width: bool,
}

/// Every page's text items. See [`PageItems`].
pub fn read_pages(pdf: &[u8], options: ReadOptions) -> Result<Vec<PageItems>, PdfError> {
    let (doc, _) = crate::load_pdf_mem(pdf)?;
    read_loaded_pages(&doc, options)
}

/// [`read_pages`] on a loaded document.
pub fn read_loaded_pages(doc: &Document, options: ReadOptions) -> Result<Vec<PageItems>, PdfError> {
    let font_cmaps = FontCMaps::from_doc_pages(doc, None);
    let selected: Vec<(u32, lopdf::ObjectId)> = doc.get_pages().into_iter().collect();
    let extraction = TextExtractionOptions {
        include_invisible: options.include_invisible,
        lean: options.lean,
        paint_order: !options.merge_lines,
        painted_width: options.painted_width,
        ..TextExtractionOptions::default()
    };
    extractor::extract_pages(doc, &font_cmaps, &selected, extraction)
        .into_iter()
        .zip(&selected)
        .map(|(page, &(page_num, page_id))| {
            let page = page?;
            let mut items = page.items;
            items.retain(|item| matches!(item.item_type, ItemType::Text));
            Ok(PageItems {
                page: page_num,
                page_box: page.page_box.unwrap_or(PageBox::LETTER),
                page_box_declared: page.page_box.is_some(),
                rotate: extractor::page_box::page_rotate_degrees(doc, page_id),
                frame_rotation: page.coords_rotated,
                items,
            })
        })
        .collect()
}
