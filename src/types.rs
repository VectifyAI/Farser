//! Shared types used across the extraction and markdown pipelines.
//!
//! Centralises `TextItem`, `TextLine`, `PdfRect`, font-width / encoding
//! type aliases, and the `ItemType` enum so that every module can import
//! them from one place.

use std::collections::HashMap;

/// Result tuple returned by page-level text extraction: text items, rectangles, line segments,
/// and whether fonts with unresolvable gid-encoded glyphs were encountered.
pub(crate) type PageExtraction = (Vec<TextItem>, Vec<PdfRect>, Vec<PdfLine>);

/// Per font (its `/BaseFont` name, or its resource name without one), how
/// the codes shown through the font's CMap fared: the codes shown, the ones
/// read from the mapped codes around them and the ones left unmapped.
/// Ordered by name so documents report their fonts the same way.
pub(crate) type CMapCoverageByFont =
    std::collections::BTreeMap<String, crate::tounicode::CidDecodeStats>;

/// The CMap coverage of one run of text of one font, with the geometry of
/// the item a content stream walker attached it to — the item the run
/// made, or the page's next item for a run that made none — once the
/// page's frame was settled, so a run the page box leaves out takes its
/// codes with it.
/// The name a font's coverage is counted under — its `/BaseFont` name, or
/// its resource name without one — shared by every run of the font on the
/// page rather than copied for each. An `Arc`, so pages can be extracted on
/// several threads.
pub(crate) type FontLabel = std::sync::Arc<str>;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RunCoverage {
    /// The run's `(x, y, width)` in the items' frame; `None` for the
    /// coverage of show operators that no item followed on the page (a
    /// trailing run of blank codes, of codes that read as nothing), which
    /// has no place to be judged by and is counted wherever it lies.
    pub(crate) position: Option<(f32, f32, f32)>,
    /// The font's `/BaseFont` name, or its resource name without one.
    pub(crate) font: FontLabel,
    pub(crate) stats: crate::tounicode::CidDecodeStats,
}

/// The coverage waiting to be attached to an item: the decodes of the
/// show operators since the last attachment, summed per font in the order
/// the fonts were used, so a blank run of one font waiting beside the next
/// run of another keeps its own name.
pub(crate) type PendingCoverage = Vec<(FontLabel, crate::tounicode::CidDecodeStats)>;

/// Per item of a content stream walker, parallel to its items like their
/// clips: the coverage of the decodes that produced the item. The coverage
/// waiting when a show operator appends items goes to the first of them,
/// nothing to the rest (one TJ array can split into several).
pub(crate) type ItemCoverage = Vec<PendingCoverage>;

/// Attach the coverage the show operators since the last attachment
/// recorded — `take` hands it over and leaves none behind — to the first of
/// the items they appended, bringing `item_coverage` up to `items_len`
/// entries. An operator that appended no item — a run of blank codes, of
/// codes that read as nothing — leaves its coverage waiting for the next
/// item appended on the page, so that its codes count where that item is;
/// the page walker keeps what is still waiting at the end of the page as a
/// run without a position.
pub(crate) fn attach_run_coverage(
    item_coverage: &mut ItemCoverage,
    items_len: usize,
    take: impl FnOnce() -> PendingCoverage,
) {
    if items_len > item_coverage.len() {
        item_coverage.push(take());
        item_coverage.resize(items_len, Vec::new());
    }
}

#[cfg(test)]
mod run_coverage_tests {
    use super::{attach_run_coverage, FontLabel, ItemCoverage, PendingCoverage};
    use crate::tounicode::CidDecodeStats;

    #[test]
    fn coverage_of_an_operator_without_an_item_waits_for_the_next_item() {
        let stats = |codes: u32| CidDecodeStats {
            codes,
            interpolated: 0,
            unmapped: 0,
        };
        let label: FontLabel = FontLabel::from("F");
        let mut pending: PendingCoverage = vec![(label.clone(), stats(1))];
        let mut coverage = ItemCoverage::new();
        // No item appended: the coverage is not taken.
        attach_run_coverage(&mut coverage, 0, || std::mem::take(&mut pending));
        assert!(coverage.is_empty());
        assert_eq!(pending.len(), 1);
        // Two items appended by the next operator: the first gets it.
        attach_run_coverage(&mut coverage, 2, || std::mem::take(&mut pending));
        assert_eq!(coverage, vec![vec![(label, stats(1))], vec![]]);
        assert!(pending.is_empty());
    }
}

// ── Font types (crate-internal) ──────────────────────────────────────

/// Font encoding map: maps byte codes to Unicode characters
pub(crate) type FontEncodingMap = HashMap<u8, char>;

/// A single-byte encoding a simple font's codes read through where its
/// `/Differences` say nothing: one of the predefined encodings named by an
/// encoding dictionary's `/BaseEncoding`, or the built-in encoding of the
/// standard Symbol and ZapfDingbats fonts, whose glyphs sit at positions
/// that have nothing to do with the Latin encodings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BaseEncoding {
    Standard,
    WinAnsi,
    MacRoman,
    MacExpert,
    Symbol,
    ZapfDingbats,
}

/// Explicit glyph encodings and narrowly verified repairs for a stale CMap.
pub(crate) struct FontEncoding {
    /// The character of each code the font's `/Differences` name by a name
    /// that reads as one (through the embedded program for a numbered
    /// name), and, beneath them, of each code the built-in encoding of an
    /// embedded Type 1 program names, for a font whose `/Encoding` names no
    /// base (see `fonts::type1_builtin_encoding`); a longer reading is in
    /// `sequences`.
    pub(crate) differences: FontEncodingMap,
    /// Codes whose entry in a stale ToUnicode CMap describes the slot's
    /// original occupant rather than the glyph the font's `/Differences`
    /// put there, and what that glyph reads as by its name: a character,
    /// the letters of a ligature, or nothing (an empty string) for a glyph
    /// whose name spells no character (see
    /// `fonts::stale_identity_cmap_overrides`).
    pub(crate) identity_overrides: HashMap<u8, String>,
    /// Codes whose embedded glyph has no outline but a positive advance:
    /// painted, they leave a gap and nothing else, so they read as spaces
    /// whatever the font's ToUnicode claims (see `blank_glyph_codes`).
    pub(crate) blank_codes: std::collections::HashSet<u8>,
    /// The encoding the codes read through where `differences` say nothing
    /// (see [`BaseEncoding`]); `None` leaves them to the standard decode.
    pub(crate) base: Option<BaseEncoding>,
    /// The predefined encoding the font declares by name (`/Encoding
    /// /WinAnsiEncoding`, written in place or as an indirect name object),
    /// which names the glyph of each code — read for a code whose ToUnicode
    /// entry is a control destination, where the standard decode reads the
    /// rest as before.
    pub(crate) named: Option<BaseEncoding>,
    /// Every code the `/Differences` array names, mapped or not, and each
    /// code other than the word space that the encoding array of an
    /// embedded Type 1 program leaves at `.notdef`, for a font whose
    /// `/Encoding` names no base (see `fonts::type1_builtin_encoding`): a
    /// code named there is that glyph, whatever the base encoding puts at
    /// it, and one that `differences` and `sequences` do not read reads as
    /// nothing.
    pub(crate) named_codes: std::collections::HashSet<u8>,
    /// Codes whose glyph stands for several characters, named by the
    /// `/Differences` or, beneath them, by the encoding array of an
    /// embedded Type 1 program: a ligature named by its components (`f_t`,
    /// `f_f_i`) or by a `uni` sequence, read as the letters it joins.
    pub(crate) sequences: HashMap<u8, String>,
}

/// All font encodings for a page
pub(crate) type PageFontEncodings = HashMap<String, FontEncoding>;

/// Font width information extracted from PDF font dictionaries
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub(crate) struct FontWidthInfo {
    /// Glyph widths: maps character code to width in font units
    pub(crate) widths: HashMap<u16, u16>,
    /// Default width for glyphs not in the widths table
    pub(crate) default_width: u16,
    /// Width of the space character (code 32) if known
    pub(crate) space_width: u16,
    /// Whether this is a CID font (2-byte character codes)
    pub(crate) is_cid: bool,
    /// Scale factor to convert font units to text space units.
    /// For Type1/TrueType: 0.001 (widths in 1000ths of em)
    /// For Type3: FontMatrix[0] (e.g., 0.00048828125 for 2048-unit grid)
    pub(crate) units_scale: f32,
    /// Writing mode: 0 = horizontal (default), 1 = vertical
    pub(crate) wmode: u8,
}

/// Glyphs a width table has to carry, all sharing one advance, before it
/// counts as fixed-pitch on the evidence of its advances alone: a
/// proportional face's ten tabular digits share theirs too.
pub(crate) const FIXED_PITCH_MIN_GLYPHS: usize = 12;

impl FontWidthInfo {
    /// Whether the glyphs in the width table share one advance: `Some(true)`
    /// when at least [`FIXED_PITCH_MIN_GLYPHS`] codes carry a positive
    /// width and every one of them is the same (a hair's breadth of
    /// rounding apart), `Some(false)` when two positive widths differ,
    /// `None` when the table is too small to say. Zero widths are codes
    /// without a glyph (or combining marks) and do not count either way;
    /// a CID font's default width covers glyphs the table does not list
    /// and is not read.
    pub(crate) fn fixed_pitch_by_advance(&self) -> Option<bool> {
        let mut count = 0usize;
        let mut low = u16::MAX;
        let mut high = 0u16;
        for &width in self.widths.values() {
            if width == 0 {
                continue;
            }
            count += 1;
            low = low.min(width);
            high = high.max(width);
        }
        if count == 0 {
            return None;
        }
        // Widths are written in thousandths of the em (or the Type3 glyph
        // space): a unit of rounding between two writings of one advance is
        // still one advance.
        let tolerance = (f32::from(high) * 0.002).max(1.0);
        if f32::from(high - low) > tolerance {
            return Some(false);
        }
        (count >= FIXED_PITCH_MIN_GLYPHS).then_some(true)
    }
}

/// All font width info for a page, keyed by font resource name
pub(crate) type PageFontWidths = HashMap<String, FontWidthInfo>;

/// Whether each font resource of a page is composite (`/Subtype /Type0`): a
/// composite font's codes are as wide as its CMap says, every other font
/// shows one byte per code (PDF 32000-1:2008, 9.6). A font whose subtype
/// cannot be read has no entry.
pub(crate) type PageFontKinds = HashMap<String, bool>;

// ── Public types ─────────────────────────────────────────────────────

/// Type of extracted item
#[derive(Debug, Clone, Default)]
pub enum ItemType {
    /// Regular text content
    #[default]
    Text,
    /// Image placeholder
    Image,
    /// Hyperlink (with URL)
    Link(String),
    /// Form field (name: value)
    FormField,
}

/// A line segment from PDF path operators (`m`/`l`/`S`).
#[derive(Debug, Clone)]
pub struct PdfLine {
    pub x1: f32,
    pub y1: f32,
    pub x2: f32,
    pub y2: f32,
}

/// A rectangle from a PDF `re` operator (cell boundary, border, etc.)
#[derive(Debug, Clone)]
pub struct PdfRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub page: u32,
}

/// Where [`TextItem::is_bold`] came from.
///
/// The extraction reads bold from several places and reports the first of
/// them, in this order, that says the text is bold; `TextItem::bold_source`
/// carries it so a caller can tell a face whose name says bold apart from
/// one whose weight class does, and both from text merely stroked to look
/// heavier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BoldSource {
    /// A bold word or foundry style abbreviation in the font name ("Bold",
    /// "-Bd", "Black", "Demi", "-Hv", "W7"; see
    /// [`is_bold_font`](crate::extractor::is_bold_font)).
    FontName,
    /// The FontDescriptor's ForceBold flag, or the embedded font program's
    /// own bold selection (OS/2 `fsSelection`, the `head` table's
    /// `macStyle`).
    FontFlags,
    /// The weight class: `TextItem::font_weight` at or above the threshold
    /// of [`PositionOptions::bold_from_weight`](crate::PositionOptions).
    WeightClass,
    /// Text filled and stroked to look heavier (render mode 2 or 6 with a
    /// visible stroke of the fill colour) in a face that is not bold itself.
    Painted,
}

impl BoldSource {
    /// The snake_case name the JSON outputs and the Python binding use:
    /// `"font_name"`, `"font_flags"`, `"weight_class"`, `"painted"`.
    pub fn as_str(self) -> &'static str {
        match self {
            BoldSource::FontName => "font_name",
            BoldSource::FontFlags => "font_flags",
            BoldSource::WeightClass => "weight_class",
            BoldSource::Painted => "painted",
        }
    }

    /// The one of two sources an item reports when both say bold: the
    /// earlier in the order the variants are listed.
    pub(crate) fn first(a: Option<Self>, b: Option<Self>) -> Option<Self> {
        fn rank(source: BoldSource) -> u8 {
            match source {
                BoldSource::FontName => 0,
                BoldSource::FontFlags => 1,
                BoldSource::WeightClass => 2,
                BoldSource::Painted => 3,
            }
        }
        match (a, b) {
            (Some(a), Some(b)) => Some(if rank(b) < rank(a) { b } else { a }),
            (a, b) => a.or(b),
        }
    }
}

/// A text item with position information.
///
/// `x`, `y`, `width`, `height` describe the item's axis-aligned box in PDF
/// points, y-up. For ordinary horizontal text the box runs from the baseline
/// one em upward and spans the run's advance, which is what every consumer
/// historically assumed. A run shown with a rotated text matrix gets the
/// bounding box of its rotated glyph run instead — tall and thin for a
/// vertical margin stamp — and reports the angle in `rotation`.
///
/// # Coordinate frame
///
/// Items returned by the public position APIs (`extract_text_with_positions*`)
/// are relative to the page's **visible page box** —
/// `CropBox ∩ MediaBox` when the page has a CropBox, else the MediaBox; a
/// CropBox that does not overlap the MediaBox is ignored, and a page without
/// a MediaBox is measured against US Letter (see `extractor::page_box`) —
/// with the box's lower-left corner as the origin and `y` growing upward.
/// A renderer's page image and the region APIs use the same box from its
/// top-left corner with `y` growing downward, so flipping `y` by the box
/// height lets items and rendered regions be intersected directly. Raw
/// content-stream coordinates differ whenever the CropBox or MediaBox origin
/// is not `(0, 0)`. A page whose text is predominantly rotated has its frame
/// turned so the text reads left-to-right (`PageRotation`, reported by
/// `extract_text_with_positions_and_rotations_mem`) and the shift is turned
/// the same way; `/Rotate` is not applied. Inside the markdown pipeline
/// items stay in raw user space.
///
/// [`PositionFrame::Display`](crate::PositionFrame) (see
/// [`extract_text_with_positions_mem_in_frame`](crate::extract_text_with_positions_mem_in_frame))
/// reports items in the rendered page's frame instead: the visible page box
/// turned clockwise by the page's inheritable `/Rotate`, with the turn of a
/// rotated page undone, so the box and `rotation` describe the item as a
/// renderer draws it.
#[derive(Debug, Clone)]
pub struct TextItem {
    /// The text content
    pub text: String,
    /// Left edge of the item's box, in PDF points from the visible page
    /// box's left edge (see the coordinate frame note on [`TextItem`]).
    pub x: f32,
    /// Bottom edge of the item's box, in PDF points from the visible page
    /// box's bottom edge with `y` growing upward (see the coordinate frame
    /// note on [`TextItem`]). For horizontal text this is the baseline;
    /// descenders are not included. Image, link and form-field items carry
    /// their rect's bottom edge.
    pub y: f32,
    /// Horizontal extent of the box: the advance for horizontal text, the
    /// em size for a vertical run. Zero only for a horizontal run whose font
    /// carries no width information (advance unknown).
    pub width: f32,
    /// Vertical extent of the box: the rendered em size for horizontal
    /// text, the advance for a vertical run.
    pub height: f32,
    /// Rotation of the run's baseline in degrees, counter-clockwise from the
    /// page's +x axis, normalised to `[0, 360)`: `0` for ordinary
    /// left-to-right text, `90` for text reading bottom-to-top (a margin
    /// stamp rotated counter-clockwise), `270` for text reading
    /// top-to-bottom, `180` for upside-down text. Rotation-only matrices
    /// report exact multiples of 90; skewed matrices (deskewed OCR layers,
    /// diagonal watermarks) report fractional angles. A reflected text
    /// matrix has no rotation — its reading direction and its glyphs'
    /// orientation differ by a half turn — and reports how its glyphs
    /// stand: `0` for the mirrored-x matrix some producers paint
    /// right-to-left text with (upright glyphs reading left), `180` for a
    /// y-flipped one. A negative `Tf` size turns a run around and reads as
    /// `180`. `0` for items that don't come from a text matrix (images,
    /// links, form fields, OCR).
    /// On a page whose text is predominantly rotated the extractor turns
    /// the coordinate frame so the dominant runs read as `0`; upright
    /// strays then report `270` on a counter-clockwise page and `90` on a
    /// clockwise one.
    pub rotation: f32,
    /// Whether the run's advance came from font metrics. `false` when the
    /// font carries no width information (or, for an ActualText span, when
    /// the advance could not be recovered from the text matrix): the box's
    /// extent along the baseline is then an estimate of half an em per
    /// painted glyph (an ActualText span counts the glyphs it covers, not its
    /// replacement text), laid in the direction the run reads, rather than
    /// a measurement. A
    /// font that reports a genuine zero advance keeps `true`. Items that
    /// don't come from a text matrix (images, links, form fields, OCR)
    /// always report `true`.
    pub advance_known: bool,
    /// Font name: the `/BaseFont` family name ("ABCDEF+CMMI10"), which
    /// identifies the actual face (see `extractor::fonts::item_font_name`
    /// for the CID carve-out).
    pub font: String,
    /// The raw font resource tag ("F2", "T22") the item's show operator
    /// selected. This is exactly what `font` carried before 1.16.0, with
    /// the same caveats: the tag's namespace is the enclosing page or Form
    /// XObject's `/Resources` (the same tag on another page may name a
    /// different face), and an item merged from multiple runs keeps the
    /// first run's tag. Within one page it distinguishes font *programs*
    /// that share a family name (two subsets of the same face keep
    /// distinct tags), which family-keyed `font` cannot. Empty for items
    /// that don't originate from a content-stream show operator (images,
    /// links, form fields, OCR).
    pub font_tag: String,
    /// At least one source character was changed by the legacy private-use
    /// symbol cleanup. This is decoding provenance, not an OCR verdict:
    /// the rewritten value must not be assumed to be an authoritative
    /// Unicode alias. Merged items retain evidence from every contributing run;
    /// later text splits conservatively retain their source run's evidence.
    pub legacy_symbol_rewrite: bool,
    /// Font size
    pub font_size: f32,
    /// Page number (1-indexed)
    pub page: u32,
    /// Whether the font is bold: a bold word in the font name, the
    /// FontDescriptor's ForceBold flag or the embedded program's bold
    /// selection, or text filled and stroked to look heavier. With
    /// [`PositionOptions::bold_from_weight`](crate::PositionOptions) it is
    /// also `true` when `font_weight` is 600 or more.
    pub is_bold: bool,
    /// Whether the font is italic
    pub is_italic: bool,
    /// The font's weight class on the 100..=900 scale shared by CSS
    /// `font-weight` and the OS/2 `usWeightClass` field (400 regular, 700
    /// bold), read from the embedded font program's OS/2 table, else the
    /// FontDescriptor's `/FontWeight`, else a weight word in the font name
    /// ("Light", "Medium", "-Md", "Black", "W6"). `None` when none of them
    /// says, and for items that don't come from a font (images, links, form
    /// fields, OCR). Independent of `is_bold`, which stays as it was: a
    /// medium face reports `Some(500)` and `is_bold: false`.
    pub font_weight: Option<u16>,
    /// Where `is_bold` came from, so a caller can weigh the verdict against
    /// `font_weight`: the font name, the font's flags, the weight class or
    /// the way the text was painted (see [`BoldSource`]). When more than one
    /// says bold the first of them in that order is reported. `None` when
    /// `is_bold` is `false`, and for items that don't come from a font. An
    /// item merged from several runs keeps its first run's, like `font` and
    /// `font_weight`.
    pub bold_source: Option<BoldSource>,
    /// Whether the font is fixed-pitch (monospaced): `Some(true)` when the
    /// FontDescriptor's FixedPitch flag or the embedded program's `post`
    /// table says so, else measured from the font's width table — `Some(true)`
    /// when at least a dozen of its glyphs share one advance, `Some(false)`
    /// when two of them differ. `None` when the font declares nothing and no
    /// two advances differ but fewer than a dozen share one, and for items
    /// that don't come from a font. Many producers write `/Flags 4` whatever
    /// the face, so the
    /// flag is only ever read as a yes. Runs are not kept apart by it: an
    /// item merged from several runs keeps its first run's value, like
    /// `font` and `font_weight`.
    pub fixed_pitch: Option<bool>,
    /// The fill (non-stroking) colour in force when the run was shown, as
    /// 8-bit sRGB `[red, green, blue]`: the colour its glyphs are filled
    /// with in the render modes that fill (0, 2, 4, 6; see `render_mode`).
    /// DeviceRGB is read as sRGB and DeviceGray as three equal components;
    /// DeviceCMYK is converted the way the PDF specification converts it to
    /// DeviceRGB, each of red, green and blue `1 - min(1, ink + black)`. An
    /// ICCBased space is read as the device space of its component count
    /// (1, 3 or 4) without applying the profile, and an Indexed space
    /// (`/Indexed`, or its abbreviation `/I`) through its palette's base
    /// space, which may be named by another colour space resource.
    /// Components outside their range are clamped to it, and selecting a
    /// space with `cs`/`CS` sets the initial colour the PDF specification
    /// gives it: black, except a four-component ICCBased space, whose
    /// components all start at 0, which reads as white. `None` for any
    /// other colour space (Separation,
    /// DeviceN, Pattern, CalGray, CalRGB, Lab), for a colour operator whose
    /// operands do not fit its space, and for items that don't come from a
    /// content-stream show operator (images, links, form fields, OCR). The
    /// colour is graphics state: `q`/`Q` save and restore it and a Form
    /// XObject starts with the colour it was invoked under. Runs are not
    /// kept apart by it: an item merged from several runs keeps its first
    /// run's value, like `font`.
    pub fill_color: Option<[u8; 3]>,
    /// The stroking colour in force when the run was shown, as 8-bit sRGB,
    /// read like `fill_color`: the colour the glyph outlines are stroked
    /// with in the render modes that stroke (1, 2, 5, 6). `None` when
    /// unknown or not from a show operator, as for `fill_color`, and an
    /// item merged from several runs keeps its first run's value.
    pub stroke_color: Option<[u8; 3]>,
    /// The text render mode (`Tr`) the run was shown with, `0..=7`: 0 fill,
    /// 1 stroke, 2 fill then stroke, 3 neither (invisible text, the mode OCR
    /// text layers use), 4 to 6 as 0 to 2 while also adding the glyphs to
    /// the clipping path, 7 clipping only. Runs in modes 3 and 7 put no
    /// glyphs on the page, so callers can tell visible text from invisible
    /// text by it. The mode is graphics state: it holds across text objects,
    /// `q`/`Q` save and restore it, and a Form XObject starts with the mode
    /// it was invoked under; a `Tr` whose operand is not an integer in
    /// `0..=7` is ignored, as renderers ignore it. Reporting the mode leaves
    /// which runs are extracted exactly as before: invisible text is neither
    /// dropped nor added because of it. `None` for items that don't come
    /// from a content-stream show operator (images, links, form fields,
    /// OCR); an item merged from several runs keeps its first run's value.
    pub render_mode: Option<u8>,
    /// Whether the text is underlined (drawn rule/thin rect under the
    /// baseline — PDFs have no underline font flag, so this is detected
    /// geometrically after extraction; see `extractor::underline`).
    pub is_underline: bool,
    /// Whether the text is struck out (drawn rule/thin rect crossing the
    /// glyphs at mid x-height). Same geometric detection as underline,
    /// different vertical window; see `extractor::underline`.
    pub is_strikeout: bool,
    /// The strikeout that layout heuristics read as redline evidence (heuristic
    /// table detection). It equals `is_strikeout` except on strikes kept from
    /// a set of repeated same-width rules or inside a ruled table: those are
    /// emitted as decorations but leave the page's layout as it was without
    /// them.
    pub layout_strikeout: bool,
    /// Type of item (text, image, link)
    pub item_type: ItemType,
    /// Marked Content ID from the content stream's BDC/BMC operator.
    /// Used to link this item to the PDF structure tree for tagged PDFs.
    pub mcid: Option<i64>,
    /// Signed baseline offset, in points, of a superscript/subscript glyph
    /// run from the baseline of the body text it is attached to. Zero for
    /// normal text. Positive = raised above the anchor's baseline
    /// (superscript: footnote and affiliation markers, exponents), negative =
    /// lowered (subscript: chemistry indices, math). Extraction sets it when
    /// a short run is small relative to a tightly adjacent larger neighbor
    /// and sits at a real baseline offset from it; a digit-only run beside a
    /// word is instead fused into that word as Unicode super/subscript
    /// characters ("H₂O", "word²") and never carries a shift. `y` stays the
    /// glyph's own baseline; [`TextItem::line_y`] gives the anchor's.
    pub baseline_shift: f32,
}

impl TextItem {
    /// Baseline of the visual line this item belongs to: the glyphs'
    /// baseline for normal text, the anchor's baseline for a super/subscript
    /// glyph run (`baseline_shift` below it). Line grouping compares this
    /// instead of `y` so raised and lowered markers stay on their body line
    /// and upside-down runs of different sizes share theirs.
    pub fn line_y(&self) -> f32 {
        self.baseline_y() - self.baseline_shift
    }

    /// The y of the edge the glyphs stand on or hang from: `y` (the box's
    /// bottom edge) for a run within 45° of upright, `y + height` (the top
    /// edge) for one within 45° of upside-down (`is_upside_down()`, glyph
    /// orientation included for reflected matrices). Exact for level runs;
    /// for oblique ones the baseline is not horizontal and the edge is only
    /// an approximation of it, which is what line grouping then compares.
    /// Vertical runs return the box bottom `y`.
    pub fn baseline_y(&self) -> f32 {
        if self.is_upside_down() {
            self.y + self.height
        } else {
            self.y
        }
    }

    /// `true` for a glyph run flagged as a super- or subscript of a larger
    /// neighbor (non-zero `baseline_shift`).
    pub fn is_script(&self) -> bool {
        self.baseline_shift != 0.0
    }
}

impl TextItem {
    /// Whether the run reads along the page's x axis rather than its y
    /// axis: `rotation` closer to `0`/`180` than to `90`/`270`, the same
    /// 45° split the extractor uses to vote on page rotation. Layout
    /// heuristics that reason about baselines, word gaps, and column spans
    /// walk the x axis and assume this; rotated runs (margin stamps, chart
    /// axis titles, rotated table headers) return `false` and are kept out
    /// of them. Oblique runs (diagonal watermarks, deskewed OCR lines) are
    /// deliberately still `true`: the x-axis heuristics are the closest fit
    /// the pipeline has for them, exactly as before `rotation` existed, and
    /// callers needing the precise angle read `rotation` directly.
    pub fn is_horizontal(&self) -> bool {
        let r = self.rotation.rem_euclid(360.0);
        let vertical = (r > 45.0 && r < 135.0) || (r > 225.0 && r < 315.0);
        !vertical
    }

    /// Whether the run reads along +x: `rotation` within 45° of `0`. The
    /// x-ascending walks (item merging, line assembly) assume this; an
    /// upside-down run is `is_horizontal()` but reads towards -x.
    pub fn is_upright(&self) -> bool {
        let r = self.rotation.rem_euclid(360.0);
        r <= 45.0 || r >= 315.0
    }

    /// Whether the run reads towards -x: `rotation` within 45° of `180`.
    pub fn is_upside_down(&self) -> bool {
        self.is_horizontal() && !self.is_upright()
    }

    /// The item's extent perpendicular to its reading direction: `height`
    /// for an unrotated item — identical to the historical value, and the
    /// only meaningful extent for image, link, and OCR boxes — and the
    /// rendered em (`font_size`) for any rotated run, whose axis-aligned
    /// box mixes the advance into both dimensions (a long diagonal run is
    /// not a tall line). Only content-stream runs carry a non-zero
    /// `rotation`, and they set `font_size` to exactly the em height the
    /// unrotated case reports.
    pub(crate) fn cross_extent(&self) -> f32 {
        if self.rotation == 0.0 {
            self.height
        } else {
            self.font_size
        }
    }
}

#[cfg(test)]
mod formatting_tests {
    use super::{ItemType, TextItem};

    fn item(text: &str, x: f32, width: f32, strikeout: bool) -> TextItem {
        TextItem {
            text: text.to_string(),
            x,
            y: 100.0,
            width,
            height: 12.0,
            font: "F1".to_string(),
            font_tag: String::new(),
            legacy_symbol_rewrite: false,
            font_size: 12.0,
            page: 1,
            is_bold: false,
            is_italic: false,
            font_weight: None,
            bold_source: None,
            fixed_pitch: None,
            fill_color: None,
            stroke_color: None,
            render_mode: None,
            is_underline: false,
            is_strikeout: strikeout,
            layout_strikeout: strikeout,
            rotation: 0.0,
            advance_known: true,
            item_type: ItemType::Text,
            mcid: None,
            baseline_shift: 0.0,
        }
    }

    /// A body-text item at 12pt on the shared baseline.
    fn body(text: &str, x: f32, width: f32) -> TextItem {
        item(text, x, width, false)
    }

    /// A script run at 8pt, `shift` points off the 12pt body baseline
    /// (positive = raised), as `merge_subscript_items` materializes it: one
    /// item per run.
    fn script(text: &str, x: f32, width: f32, shift: f32) -> TextItem {
        let mut it = item(text, x, width, false);
        it.font_size = 8.0;
        it.height = 8.0;
        it.y += shift;
        it.baseline_shift = shift;
        it
    }

    #[test]
    fn line_y_of_an_upside_down_run_is_its_baseline() {
        // A 180° run hangs from its box top: that is the baseline its line
        // groups by, a script offset still applies below it, and an upright
        // run keeps `y`.
        let mut run = item("x", 100.0, 20.0, false);
        run.y = 500.0;
        run.height = 10.0;
        run.rotation = 180.0;
        assert_eq!(run.baseline_y(), 510.0);
        assert_eq!(run.line_y(), 510.0);
        run.baseline_shift = 2.0;
        assert_eq!(run.line_y(), 508.0);
        run.rotation = 0.0;
        assert_eq!(run.baseline_y(), 500.0);
        assert_eq!(run.line_y(), 498.0);
    }

    #[test]
    fn line_y_snaps_scripts_to_the_anchor_baseline() {
        let raised = script("1", 58.0, 4.0, 4.3);
        assert!((raised.y - 104.3).abs() < 1e-4);
        assert!((raised.line_y() - 100.0).abs() < 1e-4);
        assert!(raised.is_script());
        assert!(!body("Yibo Yan", 10.0, 48.0).is_script());
    }

    #[test]
    fn is_horizontal_follows_the_baseline_quadrant() {
        let cases = [
            (0.0, true),
            (180.0, true),
            (90.0, false),
            (270.0, false),
            (44.0, true),
            (46.0, false),
            (134.0, false),
            (136.0, true),
            (359.5, true),
            (-90.0, false),
            (450.0, false),
        ];
        for (rotation, horizontal) in cases {
            let mut probe = item("x", 0.0, 10.0, false);
            probe.rotation = rotation;
            assert_eq!(
                probe.is_horizontal(),
                horizontal,
                "rotation {rotation} should be horizontal={horizontal}"
            );
        }
    }

    #[test]
    fn cross_extent_is_the_em_box_whatever_the_orientation() {
        let mut probe = item("x", 0.0, 10.0, false);
        probe.height = 12.0;
        assert_eq!(probe.cross_extent(), 12.0);
        probe.rotation = 90.0;
        probe.width = 12.0;
        probe.height = 200.0;
        assert_eq!(probe.cross_extent(), 12.0);
        // A long diagonal run: both box extents carry the advance, the em
        // is the font size.
        probe.rotation = 30.0;
        probe.width = 180.0;
        probe.height = 110.0;
        assert_eq!(probe.cross_extent(), 12.0);
    }

    #[test]
    fn upright_and_upside_down_split_the_horizontal_half_plane() {
        let mut probe = item("x", 0.0, 10.0, false);
        for (rotation, upright, upside_down) in [
            (0.0, true, false),
            (44.0, true, false),
            (316.0, true, false),
            (180.0, false, true),
            (136.0, false, true),
            (224.0, false, true),
            (90.0, false, false),
            (270.0, false, false),
        ] {
            probe.rotation = rotation;
            assert_eq!(probe.is_upright(), upright, "upright at {rotation}");
            assert_eq!(
                probe.is_upside_down(),
                upside_down,
                "upside_down at {rotation}"
            );
        }
    }
}
