//! PDF content-stream operator state machine.
//!
//! Walks the page's content stream, tracking the graphics state and text
//! matrix, and emits `TextItem`s and `PdfRect`s.

use crate::text_utils::{decode_text_string, effective_font_size, expand_ligatures};
use crate::tounicode::FontCMaps;
use crate::types::{
    attach_run_coverage, BoldSource, FontWidthInfo, ItemCoverage, ItemType, PageExtraction,
    PdfLine, PdfRect, RunCoverage, TextItem,
};
use crate::PdfError;
use log::trace;
use lopdf::{Document, Encoding, Object, ObjectId, StringFormat};
use std::collections::HashMap;

use super::fonts::{
    build_font_encodings, build_font_kinds, build_font_widths, build_type3_scales,
    build_type3_y_flips, compute_string_width_ts, extract_text_from_operand, font_style,
    get_font_file2_obj_num, get_operand_bytes, CMapDecisionCache, FontStyle, FontStyleCache,
};
use super::geometry::{
    advanced_tm, estimated_advance_for_glyphs, estimated_advance_ts, normalize_degrees,
    reading_direction, rise_adjusted, scaled_run_geometry, PageRotation, RunGeometry,
};
use super::text_paint::{PaintResources, TextPaint};
use super::underline::UnderlineLine;
use super::word_gaps::{
    is_dependent_sign, offset_takes_spacing_back, tj_gap_thresholds, tj_tracking,
    word_gap_candidate, word_gap_threshold, PenHighWater, PendingWordGaps, WordGapCandidate,
};
use super::xobjects::{extract_form_xobject_text, get_page_xobjects, FormWalkBudget, XObjectType};
use super::{get_number, image_bbox_from_ctm, multiply_matrices};

/// Strip PDF comments (% to end of line) from content stream bytes.
///
/// Some PDF generators (e.g. PD4ML) embed comments in content streams that
/// confuse lopdf's `Content::decode` parser.  Comments inside string literals
/// (parentheses) are NOT stripped — only top-level comments.
pub(crate) fn strip_pdf_comments(data: &[u8]) -> Vec<u8> {
    // Quick check: if no '%' present, return as-is (common case)
    if !data.contains(&b'%') {
        return data.to_vec();
    }

    let mut result = Vec::with_capacity(data.len());
    let mut i = 0;
    let mut in_string = 0i32; // parenthesis nesting depth
    let mut in_hex_string = false;

    while i < data.len() {
        let b = data[i];
        match b {
            // Inside a string literal, a backslash escapes the next byte —
            // `\(`, `\)`, and `\\` must not touch the nesting depth, or a
            // later `%` glyph inside a string gets stripped as a comment,
            // corrupting the stream.
            b'\\' if in_string > 0 => {
                result.push(b);
                if let Some(&next) = data.get(i + 1) {
                    result.push(next);
                    i += 1;
                }
            }
            b'(' if !in_hex_string => {
                in_string += 1;
                result.push(b);
            }
            b')' if !in_hex_string && in_string > 0 => {
                in_string -= 1;
                result.push(b);
            }
            b'<' if in_string == 0 && !in_hex_string => {
                in_hex_string = true;
                result.push(b);
            }
            b'>' if in_hex_string => {
                in_hex_string = false;
                result.push(b);
            }
            b'%' if in_string == 0 && !in_hex_string => {
                // Skip until end of line
                while i < data.len() && data[i] != b'\n' && data[i] != b'\r' {
                    i += 1;
                }
                // Replace comment with a space to preserve token separation
                result.push(b' ');
                continue; // Don't increment i again
            }
            _ => {
                result.push(b);
            }
        }
        i += 1;
    }

    result
}

fn transform_path_point(x: f32, y: f32, ctm: &[f32; 6]) -> (f32, f32) {
    (
        x * ctm[0] + y * ctm[2] + ctm[4],
        x * ctm[1] + y * ctm[3] + ctm[5],
    )
}

fn transformed_stroke_width(
    line_width: f32,
    ctm: &[f32; 6],
    x1: f32,
    y1: f32,
    x2: f32,
    y2: f32,
) -> f32 {
    let user_width = line_width.abs();
    let dx = x2 - x1;
    let dy = y2 - y1;
    let len = (dx * dx + dy * dy).sqrt();
    if len <= f32::EPSILON {
        return user_width;
    }

    // PDF stroke width scales perpendicular to the path direction.
    let nx = -dy / len;
    let ny = dx / len;
    let ndx = nx * ctm[0] + ny * ctm[2];
    let ndy = nx * ctm[1] + ny * ctm[3];
    user_width * (ndx * ndx + ndy * ndy).sqrt()
}

/// Number of glyphs a show operand paints: one per code, two bytes per code
/// for CID fonts. Sizes the box of an ActualText span whose font carries no
/// width metrics — the replacement string's length says nothing about what
/// was painted.
pub(crate) fn shown_glyph_count(raw: Option<&[u8]>, font: Option<&FontWidthInfo>) -> usize {
    let code_size = if font.is_some_and(|f| f.is_cid) { 2 } else { 1 };
    raw.map_or(0, |bytes| bytes.len().div_ceil(code_size))
}

/// The bytes of the codes `codes` starts with that read (`decode`) as the
/// whitespace `spaces`; `cut` takes a code's reading off it.
fn space_code_bytes<'a>(
    codes: impl Iterator<Item = &'a [u8]>,
    mut spaces: &str,
    cut: for<'s> fn(&'s str, &str) -> Option<&'s str>,
    mut decode: impl FnMut(&Object) -> Option<(String, bool)>,
) -> usize {
    codes
        .take_while(|code| {
            if spaces.is_empty() {
                return false;
            }
            let label = decode(&Object::String(code.to_vec(), StringFormat::Literal));
            let rest =
                label.and_then(|(label, _)| cut(spaces, &label).filter(|_| !label.is_empty()));
            rest.map(|rest| spaces = rest).is_some()
        })
        .map(<[u8]>::len)
        .sum()
}

/// With `TextExtractionOptions::painted_width`, where a shown string's
/// painted glyphs start and end, in unscaled text-space units from the
/// string's origin. The codes that read (`decode`) as the whitespace its
/// `text` starts and ends with paint nothing: they stay out with the `Tc`
/// and `Tw` they carry. A code that reads as a letter and a space paints.
/// `None` without the option, for a string of nothing but spaces, and for
/// a font without width metrics, whose box is an estimate.
#[allow(clippy::too_many_arguments)]
pub(crate) fn painted_span_ts(
    painted_width: bool,
    raw: Option<&[u8]>,
    text: &str,
    font: Option<&FontWidthInfo>,
    font_size: f32,
    char_spacing: f32,
    word_spacing: f32,
    mut decode: impl FnMut(&Object) -> Option<(String, bool)>,
) -> Option<(f32, f32)> {
    let (true, Some(bytes), Some(font)) = (painted_width, raw, font) else {
        return None;
    };
    if text.trim().is_empty() {
        return None;
    }
    let code_size = if font.is_cid { 2 } else { 1 };
    let leading = space_code_bytes(
        bytes.chunks(code_size),
        &text[..text.len() - text.trim_start().len()],
        |spaces, label| spaces.strip_prefix(label),
        &mut decode,
    );
    let trailing = space_code_bytes(
        bytes.chunks(code_size).rev(),
        &text[text.trim_end().len()..],
        |spaces, label| spaces.strip_suffix(label),
        &mut decode,
    );
    let width =
        |shown: &[u8]| compute_string_width_ts(shown, font, font_size, char_spacing, word_spacing);
    let (start, end) = (
        width(&bytes[..leading]),
        width(&bytes[..bytes.len() - trailing]),
    );
    (end >= start).then_some((start, end))
}

/// Where a `TJ` sub-run's box starts and ends, in unscaled text-space units
/// from the array's origin: at its first and last painted glyphs (`paint_ts`)
/// when `painted` (`TextExtractionOptions::painted_width` and a font with
/// width metrics), otherwise where the pen was at its first string and is now.
pub(crate) fn sub_run_extent_ts(
    painted: bool,
    paint_ts: Option<(f32, f32)>,
    sub_start_ts: f32,
    pen_ts: f32,
) -> (f32, f32) {
    match paint_ts {
        Some((start, end)) if painted && end > start => (start, end),
        _ => (sub_start_ts, pen_ts),
    }
}

/// The matrix and advance `scaled_run_geometry` takes for the painted glyphs
/// of a string shown at `text_matrix` (see [`painted_span_ts`]).
pub(crate) fn painted_run(
    (start_ts, end_ts): (f32, f32),
    text_matrix: &[f32; 6],
    text_rise: f32,
    ctm: &[f32; 6],
    horizontal_scale: f32,
) -> ([f32; 6], Option<f32>) {
    let origin = advanced_tm(text_matrix, start_ts, horizontal_scale);
    (
        multiply_matrices(&rise_adjusted(&origin, text_rise), ctm),
        Some(end_ts - start_ts),
    )
}

/// Advance estimate, in unscaled text-space units, for a string shown with a
/// font that carries no width metrics: half an em per painted code, plus the
/// character spacing per code and the word spacing per single-byte space
/// (code 32), the way the width formula applies them. `em_ts` is the `Tf`
/// size times the Type3 scale where one applies.
pub(crate) fn estimated_string_advance_ts(
    raw: Option<&[u8]>,
    font: Option<&FontWidthInfo>,
    em_ts: f32,
    char_spacing: f32,
    word_spacing: f32,
) -> f32 {
    let Some(bytes) = raw else {
        return 0.0;
    };
    let glyphs = shown_glyph_count(raw, font);
    let spaces = if font.is_some_and(|f| f.is_cid) {
        0
    } else {
        bytes.iter().filter(|&&b| b == b' ').count()
    };
    estimated_advance_for_glyphs(glyphs, em_ts)
        + glyphs as f32 * char_spacing
        + spaces as f32 * word_spacing
}

/// A whitespace-only run painted right after the previous item, waiting for
/// the run that follows it.
///
/// Word-per-`Tj` producers paint the separating space as its own operator,
/// often squeezed with a negative `Tc` until the gap it leaves falls under
/// the word-space thresholds, and whitespace runs never become items. Once
/// the next visible run arrives and both neighbours prove to be same-size
/// alphanumeric text, the previous item gets the trailing space `(for ) Tj`
/// would have carried. Its box is left alone, so the gap stays measurable.
/// Superscripts, signs, joining punctuation and right-to-left runs keep the
/// items other stages already handle. The state belongs to one content
/// stream: a run at a Form XObject boundary is dropped, as before.
pub(crate) struct PendingSpace {
    /// Index of the item the run follows.
    after: usize,
    /// Where the run ends on the baseline, and that baseline.
    x_end: f32,
    y: f32,
    em: f32,
}

/// Gaps narrower than this many em are invisible to gap detection: the
/// widest word-space threshold in item merging is 0.13 em for lowercase
/// junctions, and line assembly uses 0.15–0.18 em. A space run that leaves
/// a wider gap between its neighbours is detected there, and their items
/// stay untouched; a gap the next run is kerned back over is not.
const SQUEEZED_SPACE_EM: f32 = 0.2;

/// Whether a junction character can take a rescued word space: letters and
/// digits of a left-to-right script.
fn takes_word_space(c: char) -> bool {
    c.is_alphanumeric() && !crate::text_utils::is_rtl_char(c)
}

/// Whether the character before a space run can end a word: a word
/// character, or closing punctuation such as the `)` of `(CFR) and`.
fn ends_word_before_space(c: char) -> bool {
    takes_word_space(c)
        || matches!(
            c,
            ')' | ']' | '}' | ',' | '.' | ';' | ':' | '!' | '?' | '%' | '"' | '’' | '”'
        )
}

impl PendingSpace {
    /// Note a whitespace-only run painted at `run` on `page`, when it
    /// starts right where the last item ends. A run continuing a pending
    /// space extends it: several squeezed runs are still one space.
    pub(crate) fn note(
        pending: Option<Self>,
        items: &[TextItem],
        run: &RunGeometry,
        page: u32,
    ) -> Option<Self> {
        let after = items.len().checked_sub(1)?;
        if let Some(mut pending) = pending {
            if pending.after == after
                && run.is_upright()
                && (run.y - pending.y).abs() <= pending.em * 0.2
                && (run.x - pending.x_end).abs() <= pending.em * 0.1
            {
                pending.x_end = pending.x_end.max(run.x + run.width);
                return Some(pending);
            }
        }
        let last = &items[after];
        if last.page != page || !matches!(last.item_type, ItemType::Text) || !last.is_upright() {
            return None;
        }
        if !last.text.chars().last().is_some_and(ends_word_before_space) {
            return None;
        }
        let em = last.font_size.abs();
        if em <= 0.0 || !run.is_upright() || run.width <= 0.0 {
            return None;
        }
        if (run.y - last.y).abs() > em * 0.2 {
            return None;
        }
        // The run must start where the previous item ends: a space painted
        // a column away is layout, not this item's word space.
        let gap = run.x - (last.x + last.width);
        if !(-em * 0.1..=em * 0.5).contains(&gap) {
            return None;
        }
        Some(Self {
            after,
            x_end: run.x + run.width,
            y: run.y,
            em,
        })
    }

    /// The next visible run is about to become an item: give the previous
    /// item its space when the two runs are same-size text with nothing but
    /// the space between them and a gap too narrow to read as one.
    pub(crate) fn resolve(self, items: &mut [TextItem], next: &RunGeometry, text: &str, size: f32) {
        if self.after + 1 != items.len() || !next.is_upright() {
            return;
        }
        if !text.chars().next().is_some_and(takes_word_space) {
            return;
        }
        let em = self.em;
        // A smaller run on a shifted baseline is a script, whose fusion
        // with its body deliberately refuses a spaced edge.
        let ratio = size.abs() / em;
        if !(0.85..=1.0 / 0.85).contains(&ratio) || (next.y - self.y).abs() > em * 0.2 {
            return;
        }
        if !(-em * 0.1..=em * 0.3).contains(&(next.x - self.x_end)) {
            return;
        }
        let last = &mut items[self.after];
        if next.x - (last.x + last.width) >= em * SQUEEZED_SPACE_EM {
            return;
        }
        if !last.text.ends_with(char::is_whitespace) {
            last.text.push(' ');
        }
    }
}

/// Reflections from `Tf` or `Tz` inside ActualText can walk the cursor back
/// over painted text or flip its glyph-up axis. Keep those run bounds so
/// cancelled advances cannot hide the replacement item's footprint. Spans
/// without reflection changes retain the existing displacement geometry.
#[derive(Default)]
struct ActualTextBounds {
    first_advance_reflection: Option<bool>,
    first_up_reflection: Option<bool>,
    changed_reflection: bool,
    bounds: Option<[f32; 4]>,
}

impl ActualTextBounds {
    fn reflection_changed(first: &mut Option<bool>, reflection: bool) -> bool {
        if let Some(first) = first {
            *first != reflection
        } else {
            *first = Some(reflection);
            false
        }
    }

    fn include(&mut self, geometry: RunGeometry, scale: f32, font_size: f32, render_mode: i32) {
        // Tf reflects both axes; Tz reflects only the advance axis. Track
        // both: flipping Tf and Tz together still flips glyph-up. A zero
        // scale has no advance direction. Its collapsed outline has no
        // fill area, but stroking it can still paint along the glyph-up axis.
        if scale == 0.0 && !matches!(render_mode, 1 | 2 | 5 | 6) {
            return;
        }
        if font_size != 0.0 {
            if scale != 0.0 {
                self.changed_reflection |= Self::reflection_changed(
                    &mut self.first_advance_reflection,
                    font_size.is_sign_negative() ^ scale.is_sign_negative(),
                );
            }
            self.changed_reflection |= Self::reflection_changed(
                &mut self.first_up_reflection,
                font_size.is_sign_negative(),
            );
        }
        let run = [
            geometry.x,
            geometry.y,
            geometry.x + geometry.width,
            geometry.y + geometry.height,
        ];
        self.bounds = Some(match self.bounds {
            Some(bounds) => [
                bounds[0].min(run[0]),
                bounds[1].min(run[1]),
                bounds[2].max(run[2]),
                bounds[3].max(run[3]),
            ],
            None => run,
        });
    }

    fn apply_to(&self, geometry: &mut RunGeometry) {
        if self.changed_reflection {
            if let Some([x1, y1, x2, y2]) = self.bounds {
                geometry.x = x1;
                geometry.y = y1;
                geometry.width = x2 - x1;
                geometry.height = y2 - y1;
            }
        }
    }
}

/// With `TextExtractionOptions::painted_width`, the text matrices at the
/// first glyph an ActualText span paints and after its last. The spaces it
/// starts and ends with stay out, as they do of any run's box.
#[derive(Default)]
struct ActualTextPaint(Option<([f32; 6], [f32; 6])>);

impl ActualTextPaint {
    /// Take in a string shown at `text_matrix`. One that does not decode
    /// paints every code it has.
    #[allow(clippy::too_many_arguments)]
    fn include(
        &mut self,
        shown: &Object,
        font: Option<&FontWidthInfo>,
        font_size: f32,
        char_spacing: f32,
        word_spacing: f32,
        text_matrix: &[f32; 6],
        horizontal_scale: f32,
        mut decode: impl FnMut(&Object) -> Option<(String, bool)>,
    ) {
        let (Some(raw), Some(info)) = (get_operand_bytes(shown), font) else {
            return;
        };
        let painted = match decode(shown).filter(|(text, _)| !text.is_empty()) {
            Some((text, _)) => painted_span_ts(
                true,
                Some(raw),
                &text,
                font,
                font_size,
                char_spacing,
                word_spacing,
                decode,
            ),
            None if raw.is_empty() => None,
            None => Some((
                0.0,
                compute_string_width_ts(raw, info, font_size, char_spacing, word_spacing),
            )),
        };
        if let Some((start_ts, end_ts)) = painted {
            let at = |ts| advanced_tm(text_matrix, ts, horizontal_scale);
            let first = self.0.map_or_else(|| at(start_ts), |(first, _)| first);
            self.0 = Some((first, at(end_ts)));
        }
    }
}

/// Switches of one page's text extraction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TextExtractionOptions {
    /// Keep invisible (Tr 3) text instead of skipping it.
    pub(crate) include_invisible: bool,
    /// Read bold from the weight class too — see
    /// `PositionOptions::bold_from_weight`.
    pub(crate) bold_from_weight: bool,
    /// The weight class from which `bold_from_weight` reads bold — see
    /// `PositionOptions::bold_weight_threshold`.
    pub(crate) bold_weight_threshold: u16,
    /// Return, per run, the codes shown through each font's CMap and how
    /// many of them the CMap had no entry for (see `RunCoverage`). Off for
    /// the passes whose caller discards it — the region and position
    /// readers, a document-wide pass gathering folio evidence — which then
    /// neither gather the runs nor sum them.
    pub(crate) cmap_coverage: bool,
    /// Text only, for the search path: skip what serves layout and styling
    /// alone — embedded font programs read for style, table-underline
    /// suppression and link annotations.
    pub(crate) lean: bool,
    /// Return each page's runs as painted, in content-stream order: skip
    /// the closing line merge (`merge_text_items_with_clips`) and the
    /// subscript merge. For `read_pages`.
    pub(crate) paint_order: bool,
    /// End a run's box at its last painted glyph, as PDFium's char boxes
    /// do, not past the positioning that follows its last string
    /// (`[(IN) 562] TJ`). For `read_pages`.
    pub(crate) painted_width: bool,
}

impl Default for TextExtractionOptions {
    fn default() -> Self {
        Self {
            include_invisible: false,
            bold_from_weight: false,
            bold_weight_threshold: DEFAULT_BOLD_WEIGHT_THRESHOLD,
            cmap_coverage: false,
            lean: false,
            paint_order: false,
            painted_width: false,
        }
    }
}

/// Weight class from which `bold_from_weight` reads `is_bold` unless told
/// otherwise: SemiBold and heavier.
pub(crate) const DEFAULT_BOLD_WEIGHT_THRESHOLD: u16 = 600;

/// `PositionOptions::bold_from_weight`: every item whose weight class is
/// `threshold` or more is bold, on the weight class's account unless the
/// font's name or flags already said so. Runs are merged after this, so a
/// run the weight makes bold stays apart from its plain neighbours the way
/// a run whose name says bold does, and runs of different weight that agree
/// on the verdict merge as usual.
pub(crate) fn read_bold_from_weight(items: &mut [TextItem], threshold: u16) {
    for item in items {
        if item.font_weight.is_some_and(|weight| weight >= threshold) {
            item.is_bold = true;
            item.bold_source = BoldSource::first(item.bold_source, Some(BoldSource::WeightClass));
        }
    }
}

/// Returns `(page_extraction, has_gid_fonts, page_rotation, skipped_invisible,
/// run_coverage)` where `has_gid_fonts` indicates the page uses fonts with
/// unresolvable gid-encoded glyphs, `page_rotation` says whether (and which
/// way) the coordinate frame was turned so predominantly rotated text reads
/// along +x — region boxes must follow it (see `PageRotation`) —
/// `skipped_invisible` reports that invisible (Tr 3) text was present but
/// suppressed — callers can use it to decide whether an `include_invisible`
/// retry could recover anything at all — and `run_coverage` gives, per run
/// of text, the codes the run showed through its font's CMap and how many
/// of them the CMap had no entry for, with the run's geometry in the
/// items' frame so a caller that leaves runs out can leave their codes
/// out too.
pub(crate) fn extract_page_text_items_with_options(
    doc: &Document,
    page_id: ObjectId,
    page_num: u32,
    font_cmaps: &FontCMaps,
    options: TextExtractionOptions,
    style_cache: &mut FontStyleCache,
    form_budget: &mut FormWalkBudget,
) -> Result<(PageExtraction, bool, PageRotation, bool, Vec<RunCoverage>), PdfError> {
    let include_invisible = options.include_invisible;
    let mut items = Vec::new();
    let mut rects: Vec<PdfRect> = Vec::new();
    let mut clip_rects: Vec<PdfRect> = Vec::new();
    let mut lines: Vec<PdfLine> = Vec::new();
    let mut underline_lines: Vec<UnderlineLine> = Vec::new();
    // Indexes of items whose raw decoded text is a multi-character RTL run
    // that may be stored in visual order (see fix_visual_order_rtl), plus a
    // count of show ops whose glyph progression walked right-to-left —
    // evidence of logical-order storage.
    let mut rtl_visual_candidates: Vec<usize> = Vec::new();
    let mut rtl_logical_runs: Vec<usize> = Vec::new();
    let mut rtl_visual_runs: Vec<usize> = Vec::new();
    // Items whose text is logical whatever the page's storage order:
    // ActualText replacements.
    let mut logical_text_items: Vec<usize> = Vec::new();

    // Path construction state for m/l/h → S/s line extraction
    let mut path_subpath_start: Option<(f32, f32)> = None;
    let mut path_current: Option<(f32, f32)> = None;
    let mut pending_lines: Vec<(f32, f32, f32, f32)> = Vec::new();
    // Completed subpaths (each a vec of line segments) for f/f* rect extraction
    let mut pending_subpaths: Vec<Vec<(f32, f32, f32, f32)>> = Vec::new();
    let mut fill_rects: Vec<PdfRect> = Vec::new();
    // `re` rects awaiting a paint operator. Underline detection must only
    // see painted rects: a `re W n` clip path or `re n` no-op draws nothing
    // on the page, so treating every `re` as ink would underline text that
    // merely sits near an invisible clip boundary.
    let mut pending_re_rects: Vec<PdfRect> = Vec::new();
    let mut painted_rects: Vec<PdfRect> = Vec::new();

    // Get fonts for encoding
    let fonts = doc.get_page_fonts(page_id).unwrap_or_default();
    let paint_resources = PaintResources::page(doc, page_id);
    // Unknown font resources may be Type3; infer stroke weight only for
    // positively resolved ordinary text fonts.
    let paintable_fonts: std::collections::HashSet<String> = fonts
        .iter()
        .filter(|(_, font)| {
            font.get(b"Subtype")
                .ok()
                .and_then(|o| o.as_name().ok())
                .is_some_and(|subtype| {
                    matches!(subtype, b"Type0" | b"Type1" | b"MMType1" | b"TrueType")
                })
        })
        .map(|(name, _)| String::from_utf8_lossy(name).into_owned())
        .collect();

    // Build font encoding maps from Differences arrays
    let (font_encodings, has_gid_fonts) =
        build_font_encodings(doc, &fonts, font_cmaps, style_cache);

    // Build font width info for accurate text positioning
    let font_widths = build_font_widths(doc, &fonts, style_cache);
    let font_kinds = build_font_kinds(&fonts);
    let type3_scales = build_type3_scales(doc, &fonts);
    let type3_y_flips = build_type3_y_flips(doc, &fonts);

    // Build maps of font resource names to their base font names and ToUnicode object refs
    let mut font_base_names: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    let mut font_tounicode_refs: std::collections::HashMap<String, u32> =
        std::collections::HashMap::new();
    let mut inline_cmaps: std::collections::HashMap<String, crate::tounicode::CMapEntry> =
        std::collections::HashMap::new();
    let mut font_styles: std::collections::HashMap<String, FontStyle> =
        std::collections::HashMap::new();
    for (font_name, font_dict) in &fonts {
        let resource_name = String::from_utf8_lossy(font_name).to_string();
        if let Ok(base_font) = font_dict.get(b"BaseFont") {
            if let Ok(name) = base_font.as_name() {
                let base_name = String::from_utf8_lossy(name).to_string();
                font_base_names.insert(resource_name.clone(), base_name);
            }
        }
        // Descriptor style flags rescue subset fonts whose BaseFont names
        // are opaque tags the name heuristics can't read. The name (the
        // resource tag for a font without one, which is what an item's
        // `font` falls back to) and the width table are read once here
        // rather than for every run.
        let style = font_style(doc, font_dict, style_cache)
            .with_name(
                font_base_names
                    .get(&resource_name)
                    .map_or(resource_name.as_str(), String::as_str),
            )
            .with_measured_pitch(font_widths.get(&resource_name));
        if style != FontStyle::default() {
            font_styles.insert(resource_name.clone(), style);
        }
        // Track ToUnicode object reference, with FontFile2 fallback for Identity-H/V.
        // Also handle inline ToUnicode streams.
        match font_dict.get(b"ToUnicode") {
            Ok(tounicode) => {
                if let Ok(obj_ref) = tounicode.as_reference() {
                    font_tounicode_refs.insert(resource_name, obj_ref.0);
                } else if let Object::Stream(s) = tounicode {
                    let data = s
                        .decompressed_content()
                        .unwrap_or_else(|_| s.content.clone());
                    if let Some(entry) =
                        crate::tounicode::build_cmap_entry_from_stream(&data, font_dict, doc, 0)
                    {
                        inline_cmaps.insert(resource_name, entry);
                    }
                }
            }
            Err(_) => {
                if let Some(ff2_obj_num) = get_font_file2_obj_num(doc, font_dict) {
                    font_tounicode_refs.insert(resource_name, ff2_obj_num);
                }
            }
        }
    }

    // Cache font encodings from lopdf (once per font, not per text operand).
    // This avoids re-parsing ToUnicode CMap streams for every Tj/TJ operator.
    let mut encoding_cache: HashMap<String, Encoding<'_>> = HashMap::new();
    for (font_name, font_dict) in &fonts {
        let name = String::from_utf8_lossy(font_name).to_string();
        if let Ok(enc) = font_dict.get_font_encoding(doc) {
            encoding_cache.insert(name, enc);
        }
    }

    let mut cmap_decisions = CMapDecisionCache::new();

    // Get XObjects (images) from page resources
    let xobjects = get_page_xobjects(doc, page_id);

    // Get content, bounding decompression so a page-content bomb skips the
    // page instead of exhausting memory — same degradation as the operator
    // cap below.
    use crate::extractor::content_decode::MAX_PAGE_CONTENT_BYTES;
    let content_data = match doc.get_page_content_with_limit(page_id, MAX_PAGE_CONTENT_BYTES) {
        Ok(data) => data,
        Err(e) => {
            log::warn!(
                "page {}: skipping extraction — content stream exceeds {} decompressed bytes: {}",
                page_num,
                MAX_PAGE_CONTENT_BYTES,
                e
            );
            return Ok((
                (Vec::new(), Vec::new(), Vec::new()),
                false,
                PageRotation::Upright,
                false,
                Vec::new(),
            ));
        }
    };

    // Strip PDF comments (% to end of line) from the content stream.
    // Some PDF generators (e.g. PD4ML) embed comments that confuse lopdf's
    // Content::decode parser, causing it to skip operators like ET and Q.
    let content_data = strip_pdf_comments(&content_data);

    let content = match super::content_decode::decode_content_bounded(
        &content_data,
        super::content_decode::MAX_PAGE_OPERATIONS,
    )? {
        Some(content) => content,
        None => {
            log::warn!(
                "page {}: skipping extraction — content stream exceeds {} operations",
                page_num,
                super::content_decode::MAX_PAGE_OPERATIONS
            );
            return Ok((
                (Vec::new(), Vec::new(), Vec::new()),
                false,
                PageRotation::Upright,
                false,
                Vec::new(),
            ));
        }
    };

    // Graphics state tracking
    let mut ctm = [1.0f32, 0.0, 0.0, 1.0, 0.0, 0.0]; // Current Transformation Matrix
    let mut text_rendering_mode: i32 = 0; // 0=fill, 1=stroke, 2=fill+stroke, 3=invisible
                                          // Invisible (Tr 3) text was present but suppressed — reported to callers
                                          // so an include_invisible retry is attempted only when it can recover.
    let mut skipped_invisible = false;
    let mut line_width: f32 = 1.0;
    let mut text_paint = TextPaint::default();
    // The fill colour is graphics state too: white text on the page shows
    // nothing, and a form invoked under it inherits the white.
    let mut fill_is_white = false;
    #[derive(Clone)]
    struct SavedGraphicsState {
        ctm: [f32; 6],
        text_rendering_mode: i32,
        line_width: f32,
        text_paint: TextPaint,
        fill_is_white: bool,
        char_spacing: f32,
        word_spacing: f32,
        horizontal_scale: f32,
        text_rise: f32,
        text_leading: f32,
        current_font: String,
        current_font_size: f32,
    }
    let mut gstate_stack: Vec<SavedGraphicsState> = Vec::new();

    // Text state tracking
    let mut current_font = String::new();
    let mut current_font_size: f32 = 12.0;
    let mut text_leading: f32 = 0.0; // TL parameter (in text-space units)
    let mut char_spacing: f32 = 0.0; // Tc parameter (extra spacing per character, unscaled)
    let mut word_spacing: f32 = 0.0; // Tw parameter (extra spacing per space char, unscaled)
    let mut horizontal_scale: f32 = 1.0; // Tz, stored as a ratio
    let mut pending_space: Option<PendingSpace> = None; // squeezed space run awaiting its next run
    let mut pending_word_gaps: Option<PendingWordGaps> = None; // wide-spaced boundary string awaiting its next run
    let mut text_rise: f32 = 0.0; // Ts parameter (baseline shift for super/subscripts, unscaled)
    let mut text_matrix = [1.0f32, 0.0, 0.0, 1.0, 0.0, 0.0];
    let mut line_matrix = [1.0f32, 0.0, 0.0, 1.0, 0.0, 0.0];
    let mut in_text_block = false;

    // Track text direction votes. For each shown run, if |combined[0]| >=
    // |combined[1]| the text runs horizontally (normal); otherwise it is
    // rotated ~90°, one way or the other (see `RotationVotes::cast`).
    let mut rotation_votes = RotationVotes::default();

    // Marked content tracking: (ActualText, MCID) per nesting level
    struct MarkedContentEntry {
        actual_text: Option<String>,
        mcid: Option<i64>,
    }
    let mut marked_content_stack: Vec<MarkedContentEntry> = Vec::new();
    let mut suppress_glyph_extraction = false;
    let mut actual_text_start_tm: Option<[f32; 6]> = None; // text matrix at BDC entry
    let mut actual_text_glyph_tm: Option<[f32; 6]> = None; // text matrix at first glyph inside BDC
                                                           // Text rise in effect at each captured matrix — the item must render at
                                                           // the rise of its GLYPHS, not whatever rise is set by EMC time.
    let mut actual_text_start_scale: f32 = 1.0;
    let mut actual_text_glyph_scale: Option<f32> = None;
    let mut actual_text_start_rise: f32 = 0.0;
    let mut actual_text_glyph_rise: Option<f32> = None;
    let mut actual_text_glyph_font: Option<String> = None; // font that painted the span's first glyph
    let mut actual_text_glyph_font_size: Option<f32> = None; // `Tf` size in force for that glyph, sign included
    let mut actual_text_glyph_paint: Option<TextPaint> = None; // paint state in force for that glyph
    let mut actual_text_glyphs_measured: bool = true; // every painted font had width metrics
    let mut actual_text_estimate_ts: f32 = 0.0; // estimate accumulated per painted run, its own size and spacing
                                                // Glyphs painted inside the current ActualText span: sizes the span's box
                                                // when its font has no width metrics.
    let mut actual_text_glyph_count: usize = 0;
    let mut actual_text_bounds = ActualTextBounds::default();
    let mut actual_text_painted = ActualTextPaint::default();
    /// Get the innermost MCID from the marked content stack.
    fn current_mcid(stack: &[MarkedContentEntry]) -> Option<i64> {
        stack.iter().rev().find_map(|e| e.mcid)
    }

    let mut clips = super::clip_boundaries::ClipTracker::default();
    let mut item_clips = Vec::new();
    // The CMap coverage of each item, parallel to `items` like its clip.
    let mut item_coverage: ItemCoverage = Vec::new();
    let mut shown_clip = None;
    for op in &content.operations {
        // Record all items appended by the preceding operator, including paths
        // that continue the loop early. Forms and ActualText remain unproven.
        item_clips.resize(items.len(), shown_clip);
        attach_run_coverage(&mut item_coverage, items.len(), || {
            cmap_decisions.take_run_coverage()
        });
        clips.observe(&op.operator, &op.operands, ctm);
        shown_clip = match op.operator.as_str() {
            "Tj" | "TJ" | "'" | "\"" => clips.rect(),
            _ => None,
        };
        trace!("{} {:?}", op.operator, op.operands);
        text_paint.observe(&op.operator, &op.operands, &paint_resources);
        match op.operator.as_str() {
            "q" => {
                // Save graphics state
                gstate_stack.push(SavedGraphicsState {
                    ctm,
                    text_rendering_mode,
                    line_width,
                    text_paint: text_paint.clone(),
                    fill_is_white,
                    char_spacing,
                    word_spacing,
                    horizontal_scale,
                    text_rise,
                    text_leading,
                    current_font: current_font.clone(),
                    current_font_size,
                });
            }
            "Q" => {
                // Restore graphics state
                if let Some(saved) = gstate_stack.pop() {
                    ctm = saved.ctm;
                    text_rendering_mode = saved.text_rendering_mode;
                    line_width = saved.line_width;
                    text_paint = saved.text_paint;
                    fill_is_white = saved.fill_is_white;
                    char_spacing = saved.char_spacing;
                    word_spacing = saved.word_spacing;
                    horizontal_scale = saved.horizontal_scale;
                    text_rise = saved.text_rise;
                    text_leading = saved.text_leading;
                    current_font = saved.current_font;
                    current_font_size = saved.current_font_size;
                }
            }
            "cm" => {
                // Concatenate matrix to CTM
                if op.operands.len() >= 6 {
                    let new_matrix = [
                        get_number(&op.operands[0]).unwrap_or(1.0),
                        get_number(&op.operands[1]).unwrap_or(0.0),
                        get_number(&op.operands[2]).unwrap_or(0.0),
                        get_number(&op.operands[3]).unwrap_or(1.0),
                        get_number(&op.operands[4]).unwrap_or(0.0),
                        get_number(&op.operands[5]).unwrap_or(0.0),
                    ];
                    ctm = multiply_matrices(&new_matrix, &ctm);
                }
            }
            "w" => {
                if let Some(width) = op.operands.first().and_then(get_number) {
                    line_width = width;
                }
            }
            "g" => {
                if let Some(gray) = op.operands.first().and_then(get_number) {
                    fill_is_white = gray > 0.95;
                }
            }
            "rg" => {
                if op.operands.len() >= 3 {
                    let r = get_number(&op.operands[0]).unwrap_or(0.0);
                    let g = get_number(&op.operands[1]).unwrap_or(0.0);
                    let b = get_number(&op.operands[2]).unwrap_or(0.0);
                    fill_is_white = r > 0.95 && g > 0.95 && b > 0.95;
                }
            }
            "k" => {
                if op.operands.len() >= 4 {
                    let c = get_number(&op.operands[0]).unwrap_or(1.0);
                    let m = get_number(&op.operands[1]).unwrap_or(1.0);
                    let y = get_number(&op.operands[2]).unwrap_or(1.0);
                    let k = get_number(&op.operands[3]).unwrap_or(1.0);
                    fill_is_white = c < 0.05 && m < 0.05 && y < 0.05 && k < 0.05;
                }
            }
            "sc" | "scn" => {
                let nums: Vec<f32> = op.operands.iter().filter_map(get_number).collect();
                match nums.len() {
                    3 => {
                        fill_is_white = nums[0] > 0.95 && nums[1] > 0.95 && nums[2] > 0.95;
                    }
                    4 => {
                        fill_is_white =
                            nums[0] < 0.05 && nums[1] < 0.05 && nums[2] < 0.05 && nums[3] < 0.05;
                    }
                    _ => fill_is_white = false,
                }
            }
            "BT" => {
                // Begin text block
                in_text_block = true;
                text_matrix = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
                line_matrix = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
                // Keep the existing invisible-layer extraction policy. The
                // separate paint state retains Tr for weight inference.
                text_rendering_mode = 0;
            }
            "ET" => {
                // End text block. A wide-spaced boundary string is continued
                // within its text object; a later object's geometry is
                // unrelated to it.
                in_text_block = false;
                pending_word_gaps = None;
            }
            "Tf" => {
                // Set font and size
                if op.operands.len() >= 2 {
                    if let Ok(name) = op.operands[0].as_name() {
                        current_font = String::from_utf8_lossy(name).to_string();
                    }
                    if let Ok(size) = op.operands[1].as_f32() {
                        current_font_size = size;
                    } else if let Ok(size) = op.operands[1].as_i64() {
                        current_font_size = size as f32;
                    }
                }
            }
            "TL" => {
                // Set text leading (used by T*, ', and " operators)
                if let Some(tl) = op.operands.first().and_then(get_number) {
                    text_leading = tl;
                }
            }
            "Tr" => {
                // Set text rendering mode (3 = invisible / OCR overlay)
                if let Some(mode) = op.operands.first().and_then(get_number) {
                    text_rendering_mode = mode as i32;
                }
            }
            "Tc" => {
                // Set character spacing (extra space added after each character)
                if let Some(tc) = op.operands.first().and_then(get_number) {
                    char_spacing = tc;
                }
            }
            "Tw" => {
                // Set word spacing (extra space added for each space character)
                if let Some(tw) = op.operands.first().and_then(get_number) {
                    word_spacing = tw;
                }
            }
            "Tz" => {
                if let Some(scale) = op.operands.first().and_then(get_number) {
                    if scale.is_finite() {
                        horizontal_scale = scale / 100.0;
                    }
                }
            }
            "Ts" => {
                // Set text rise (baseline shift for superscripts/subscripts)
                if let Some(ts) = op.operands.first().and_then(get_number) {
                    text_rise = ts;
                }
            }
            "Td" | "TD" => {
                // Move text position: TLM = T(tx,ty) × TLM; Tm = TLM
                // tx,ty are in text space — must be scaled by the text line matrix
                if op.operands.len() >= 2 {
                    let tx = get_number(&op.operands[0]).unwrap_or(0.0);
                    let ty = get_number(&op.operands[1]).unwrap_or(0.0);
                    line_matrix[4] += tx * line_matrix[0] + ty * line_matrix[2];
                    line_matrix[5] += tx * line_matrix[1] + ty * line_matrix[3];
                    text_matrix = line_matrix;
                    if op.operator == "TD" {
                        text_leading = -ty;
                    }
                }
            }
            "Tm" => {
                // Set text matrix
                if op.operands.len() >= 6 {
                    for (i, operand) in op.operands.iter().take(6).enumerate() {
                        text_matrix[i] =
                            get_number(operand).unwrap_or(if i == 0 || i == 3 { 1.0 } else { 0.0 });
                    }
                    line_matrix = text_matrix;
                }
            }
            "T*" => {
                // Move to start of next line: equivalent to 0 -TL Td
                let tl = if text_leading != 0.0 {
                    text_leading
                } else {
                    current_font_size * 1.2
                };
                line_matrix[4] += (-tl) * line_matrix[2]; // Usually 0 for non-rotated text
                line_matrix[5] += (-tl) * line_matrix[3];
                text_matrix = line_matrix;
            }
            "Tj" => {
                // Show text string
                if in_text_block && !op.operands.is_empty() {
                    // Where this run starts says whether the run before it, a
                    // wide-spaced boundary string, had its spacing taken back.
                    // An empty show paints nothing and decides nothing.
                    if get_operand_bytes(&op.operands[0]).is_some_and(|raw| !raw.is_empty()) {
                        if let Some(pending) = pending_word_gaps.take() {
                            pending.resolve(&mut items, &text_matrix, &ctm);
                        }
                    }
                    // Advance text matrix regardless of visibility
                    let w_ts_opt = font_widths.get(&current_font).and_then(|fi| {
                        get_operand_bytes(&op.operands[0]).map(|raw| {
                            compute_string_width_ts(
                                raw,
                                fi,
                                current_font_size,
                                char_spacing,
                                word_spacing,
                            )
                        })
                    });
                    let glyph_count = shown_glyph_count(
                        get_operand_bytes(&op.operands[0]),
                        font_widths.get(&current_font),
                    );
                    let em_ts =
                        current_font_size * type3_scales.get(&current_font).copied().unwrap_or(1.0);
                    // Without width metrics the cursor moves by the same
                    // estimate the run's box carries, so following runs do
                    // not pile up on one origin.
                    let estimate_ts = estimated_string_advance_ts(
                        get_operand_bytes(&op.operands[0]),
                        font_widths.get(&current_font),
                        em_ts,
                        char_spacing,
                        word_spacing,
                    );
                    // ActualText: suppress glyph extraction, just advance text matrix.
                    // Capture the FIRST glyph's text matrix as the rendering position
                    // for the ActualText item. Td ops between BDC and the first Tj
                    // may have moved the position to the correct line — the BDC-entry
                    // position (actual_text_start_tm) can be on the previous line.
                    if suppress_glyph_extraction {
                        // The first *painted* glyph decides the span's position
                        // and state; an empty show is not it.
                        if actual_text_glyph_tm.is_none() && glyph_count > 0 {
                            actual_text_glyph_tm = Some(text_matrix);
                            actual_text_glyph_rise = Some(text_rise);
                            actual_text_glyph_font = Some(current_font.clone());
                            actual_text_glyph_paint = Some(text_paint.clone());
                            actual_text_glyph_font_size = Some(current_font_size);
                            actual_text_glyph_scale = Some(horizontal_scale);
                        }
                        actual_text_glyph_count += glyph_count;
                        actual_text_glyphs_measured &= w_ts_opt.is_some();
                        actual_text_estimate_ts += estimate_ts * horizontal_scale;
                        if glyph_count > 0 {
                            let combined =
                                multiply_matrices(&rise_adjusted(&text_matrix, text_rise), &ctm);
                            let rendered_size = effective_font_size(current_font_size, &combined)
                                * type3_scales.get(&current_font).copied().unwrap_or(1.0);
                            actual_text_bounds.include(
                                scaled_run_geometry(
                                    &combined,
                                    w_ts_opt,
                                    estimate_ts,
                                    rendered_size.copysign(current_font_size),
                                    type3_y_flips.contains(&current_font),
                                    horizontal_scale,
                                ),
                                horizontal_scale,
                                current_font_size,
                                text_rendering_mode,
                            );
                        }
                        if options.painted_width {
                            actual_text_painted.include(
                                &op.operands[0],
                                font_widths.get(&current_font),
                                current_font_size,
                                char_spacing,
                                word_spacing,
                                &text_matrix,
                                horizontal_scale,
                                |code| {
                                    cmap_decisions.without_coverage(|decisions| {
                                        extract_text_from_operand(
                                            code,
                                            &current_font,
                                            font_base_names.get(&current_font).map(|s| s.as_str()),
                                            font_cmaps,
                                            &font_tounicode_refs,
                                            &inline_cmaps,
                                            &font_encodings,
                                            &encoding_cache,
                                            decisions,
                                            &font_widths,
                                            &font_kinds,
                                        )
                                    })
                                },
                            );
                        }
                        let cursor_ts = w_ts_opt.unwrap_or(estimate_ts);
                        text_matrix[4] += cursor_ts * horizontal_scale * text_matrix[0];
                        text_matrix[5] += cursor_ts * horizontal_scale * text_matrix[1];
                        continue;
                    }
                    // Skip invisible (Tr=3) text but still advance text matrix.
                    // For Mixed/template PDFs, include_invisible=true extracts
                    // the OCR text layer that sits behind scanned images.
                    if text_rendering_mode == 3 && !include_invisible {
                        if op
                            .operands
                            .first()
                            .and_then(get_operand_bytes)
                            .is_some_and(|raw| !raw.is_empty())
                        {
                            skipped_invisible = true;
                        }
                        let cursor_ts = w_ts_opt.unwrap_or(estimate_ts);
                        text_matrix[4] += cursor_ts * horizontal_scale * text_matrix[0];
                        text_matrix[5] += cursor_ts * horizontal_scale * text_matrix[1];
                        continue;
                    }
                    if let Some((text, legacy_symbol_rewrite)) = extract_text_from_operand(
                        &op.operands[0],
                        &current_font,
                        font_base_names.get(&current_font).map(|s| s.as_str()),
                        font_cmaps,
                        &font_tounicode_refs,
                        &inline_cmaps,
                        &font_encodings,
                        &encoding_cache,
                        &mut cmap_decisions,
                        &font_widths,
                        &font_kinds,
                    ) {
                        let combined =
                            multiply_matrices(&rise_adjusted(&text_matrix, text_rise), &ctm);
                        let rendered_size = effective_font_size(current_font_size, &combined)
                            * type3_scales.get(&current_font).copied().unwrap_or(1.0);
                        let (run_combined, run_ts) = match painted_span_ts(
                            options.painted_width,
                            get_operand_bytes(&op.operands[0]),
                            &text,
                            font_widths.get(&current_font),
                            current_font_size,
                            char_spacing,
                            word_spacing,
                            |code| {
                                cmap_decisions.without_coverage(|decisions| {
                                    extract_text_from_operand(
                                        code,
                                        &current_font,
                                        font_base_names.get(&current_font).map(|s| s.as_str()),
                                        font_cmaps,
                                        &font_tounicode_refs,
                                        &inline_cmaps,
                                        &font_encodings,
                                        &encoding_cache,
                                        decisions,
                                        &font_widths,
                                        &font_kinds,
                                    )
                                })
                            },
                        ) {
                            Some(painted_ts) => painted_run(
                                painted_ts,
                                &text_matrix,
                                text_rise,
                                &ctm,
                                horizontal_scale,
                            ),
                            None => (combined, w_ts_opt),
                        };
                        let geometry = scaled_run_geometry(
                            &run_combined,
                            run_ts,
                            if glyph_count > 0 {
                                estimate_ts
                            } else {
                                estimated_advance_ts(&text, em_ts)
                            },
                            rendered_size.copysign(current_font_size),
                            type3_y_flips.contains(&current_font),
                            horizontal_scale,
                        );
                        let cursor_ts = w_ts_opt.unwrap_or(estimate_ts);
                        text_matrix[4] += cursor_ts * horizontal_scale * text_matrix[0];
                        text_matrix[5] += cursor_ts * horizontal_scale * text_matrix[1];
                        // Only create text item for non-whitespace; whitespace
                        // still advances the text matrix above so gap detection
                        // works, and a space run hands its word space to the
                        // item it follows.
                        if text.trim().is_empty() {
                            pending_space = PendingSpace::note(
                                pending_space.take(),
                                &items,
                                &geometry,
                                page_num,
                            );
                        } else {
                            if let Some(pending) = pending_space.take() {
                                pending.resolve(&mut items, &geometry, &text, rendered_size);
                            }
                            rotation_votes.cast_direction(reading_direction(
                                &combined,
                                current_font_size * horizontal_scale,
                            ));
                            let base_font = font_base_names
                                .get(&current_font)
                                .map(|s| s.as_str())
                                .unwrap_or(&current_font);
                            let style = font_styles.get(&current_font).copied().unwrap_or_default();
                            if crate::text_utils::is_visual_rtl_candidate(&text) {
                                // combined[0] is the device-space advance
                                // direction: forward paint order means the
                                // string may be stored in visual order, a
                                // mirrored matrix already paints right-to-left
                                // (logical storage). Rotated matrices carry no
                                // horizontal evidence and stay neutral — same
                                // dominance test as the rotation votes above.
                                if combined[0].abs() > combined[1].abs() {
                                    if combined[0] * horizontal_scale > 0.0 {
                                        rtl_visual_candidates.push(items.len());
                                        if !crate::text_utils::white_fill_hides(
                                            text_rendering_mode,
                                            fill_is_white,
                                        ) && crate::text_utils::render_mode_paints(
                                            text_rendering_mode,
                                        ) && crate::text_utils::is_visual_rtl_run(&text)
                                        {
                                            rtl_visual_runs.push(items.len());
                                        }
                                    } else {
                                        rtl_logical_runs.push(items.len());
                                    }
                                }
                            }
                            let painted_bold = paintable_fonts.contains(&current_font)
                                && text_paint.adds_bold(&text, rendered_size, base_font, &ctm);
                            let paint = text_paint.run_paint();
                            items.push(TextItem {
                                text: expand_ligatures(&text),
                                x: geometry.x,
                                y: geometry.y,
                                width: geometry.width,
                                height: geometry.height,
                                font: crate::extractor::fonts::item_font_name(
                                    &current_font,
                                    base_font,
                                )
                                .to_string(),
                                font_tag: current_font.clone(),
                                legacy_symbol_rewrite,
                                font_size: rendered_size,
                                page: page_num,
                                is_bold: style.bold || painted_bold,
                                is_italic: style.italic,
                                font_weight: style.weight,
                                bold_source: style
                                    .bold_source
                                    .or(painted_bold.then_some(BoldSource::Painted)),
                                fixed_pitch: style.fixed_pitch,
                                fill_color: paint.fill_color,
                                stroke_color: paint.stroke_color,
                                render_mode: Some(paint.render_mode),
                                is_underline: false,
                                is_strikeout: false,
                                layout_strikeout: false,
                                rotation: geometry.rotation,
                                advance_known: geometry.advance_known,
                                item_type: ItemType::Text,
                                mcid: current_mcid(&marked_content_stack),
                                baseline_shift: 0.0,
                            });
                            // A short string with word-gap character spacing
                            // shows its spaces once the next run proves the
                            // spacing after it was taken back (see `word_gaps`).
                            pending_word_gaps =
                                get_operand_bytes(&op.operands[0]).and_then(|raw| {
                                    PendingWordGaps::for_shown_string(
                                        items.len() - 1,
                                        raw,
                                        &text,
                                        font_widths.get(&current_font),
                                        current_font_size,
                                        char_spacing,
                                        word_spacing,
                                        &text_matrix,
                                        &ctm,
                                        horizontal_scale,
                                        |code| {
                                            cmap_decisions.without_coverage(|decisions| {
                                                extract_text_from_operand(
                                                    code,
                                                    &current_font,
                                                    font_base_names
                                                        .get(&current_font)
                                                        .map(|s| s.as_str()),
                                                    font_cmaps,
                                                    &font_tounicode_refs,
                                                    &inline_cmaps,
                                                    &font_encodings,
                                                    &encoding_cache,
                                                    decisions,
                                                    &font_widths,
                                                    &font_kinds,
                                                )
                                            })
                                        },
                                    )
                                });
                        }
                    }
                }
            }
            "TJ" => {
                // Show text with positioning — split at column-sized gaps
                if in_text_block && !op.operands.is_empty() {
                    if let Ok(array) = op.operands[0].as_array() {
                        let font_info = font_widths.get(&current_font);
                        // Numeric-only TJ arrays (pure kerning) show no
                        // text — they must not trigger the invisible retry.
                        if text_rendering_mode == 3
                            && !include_invisible
                            && array
                                .iter()
                                .any(|el| get_operand_bytes(el).is_some_and(|raw| !raw.is_empty()))
                        {
                            skipped_invisible = true;
                        }
                        let is_invisible = (text_rendering_mode == 3 && !include_invisible)
                            || suppress_glyph_extraction;
                        // Word-space threshold for `TJ` offsets and character
                        // spacing alike, from the font metrics when available.
                        let space_threshold = word_gap_threshold(font_info);
                        // A tracked display run — one glyph per string, the
                        // letter spacing as the offset between them — is
                        // judged over its own tracking (see `tj_tracking`
                        // and `tj_gap_thresholds`); a run that shows nothing
                        // is not read for it. The reader decodes the glyphs
                        // of a run in the tracking band — to weigh its
                        // letters against its punctuation, and to check the
                        // case of a widely spaced one — on a copy of the
                        // CMap decisions, so the glyphs it samples do not
                        // count twice when the loop below decodes them.
                        let tracking = if is_invisible {
                            None
                        } else {
                            let mut probe_decisions: Option<CMapDecisionCache> = None;
                            tj_tracking(array, font_info, space_threshold, |element| {
                                extract_text_from_operand(
                                    element,
                                    &current_font,
                                    font_base_names.get(&current_font).map(|s| s.as_str()),
                                    font_cmaps,
                                    &font_tounicode_refs,
                                    &inline_cmaps,
                                    &font_encodings,
                                    &encoding_cache,
                                    probe_decisions.get_or_insert_with(|| cmap_decisions.clone()),
                                    &font_widths,
                                    &font_kinds,
                                )
                            })
                        };
                        let baseline_horizontal = {
                            let combined = multiply_matrices(&text_matrix, &ctm);
                            combined[0].abs() >= combined[1].abs()
                        };
                        let (word_gap, split_gap) =
                            tj_gap_thresholds(space_threshold, tracking, baseline_horizontal);

                        // Track sub-items for column-gap splitting:
                        // (text, start_width_ts, end_width_ts)
                        let mut sub_items: Vec<(String, f32, f32, f32, bool)> = Vec::new();
                        let mut current_text = String::new();
                        let mut current_symbol_rewrite = false;
                        let mut current_estimate_ts: f32 = 0.0; // metric-less estimate of `current_text`
                        let mut sub_start_width_ts: f32 = 0.0;
                        let mut total_width_ts: f32 = 0.0;
                        // A sub-run's box starts at its first painted glyph.
                        // Positioning ahead of that glyph — `[-2973 (oduction)]
                        // TJ` rejoining a word whose head was painted first
                        // from another `Tm` — carries the pen from the `Tm`
                        // origin, not the box.
                        let mut sub_run_painted = false;
                        // Positive TJ offsets beyond a space width move the pen
                        // backward past painted glyphs — logical-order RTL
                        // producers position runs right-to-left this way.
                        let mut backward_jump = false;
                        // The farthest the pen has been, for a return from a
                        // zero-advance sign placed behind it: no gap opens on
                        // the page until the pen is past the mark again (see
                        // `PenHighWater`).
                        let mut pen_high_water = PenHighWater::new();
                        // Where the sub-run's first painted glyph starts and
                        // its last one's advance ends, for
                        // `TextExtractionOptions::painted_width`.
                        let mut paint_ts: Option<(f32, f32)> = None;
                        // The array's last string, when it is a wide-spaced
                        // boundary string, and the sub-run text before it.
                        let mut deferred_word_gaps: Option<(String, WordGapCandidate)> = None;
                        // Only positioning may follow the array's last string;
                        // the next run decides for a candidate there.
                        let last_string_index = array.iter().rposition(|el| {
                            get_operand_bytes(el).is_some_and(|raw| !raw.is_empty())
                        });
                        for (index, element) in array.iter().enumerate() {
                            match element {
                                Object::Integer(n) => {
                                    let n_val = *n as f32;
                                    let displacement = -n_val / 1000.0 * current_font_size;
                                    // The offset as the thresholds judge it:
                                    // itself, or on a return from a sign placed
                                    // behind the high-water mark only the
                                    // travel beyond the mark.
                                    let judged = pen_high_water.judge_offset(
                                        n_val,
                                        total_width_ts,
                                        total_width_ts + displacement,
                                        current_font_size,
                                    );
                                    // A true backtrack puts the pen behind the
                                    // current segment's start — plain positive
                                    // kerning never does.
                                    if n_val > space_threshold
                                        && !current_text.is_empty()
                                        && total_width_ts + displacement < sub_start_width_ts
                                    {
                                        backward_jump = true;
                                    }
                                    if !is_invisible
                                        && judged < -split_gap
                                        && !current_text.is_empty()
                                    {
                                        // Column gap: flush current segment
                                        let (start_ts, end_ts) = sub_run_extent_ts(
                                            options.painted_width && font_info.is_some(),
                                            paint_ts.take(),
                                            sub_start_width_ts,
                                            total_width_ts,
                                        );
                                        sub_items.push((
                                            std::mem::take(&mut current_text),
                                            start_ts,
                                            end_ts,
                                            std::mem::take(&mut current_estimate_ts),
                                            std::mem::take(&mut current_symbol_rewrite),
                                        ));
                                        total_width_ts += displacement;
                                        sub_start_width_ts = total_width_ts;
                                        sub_run_painted = false;
                                    } else {
                                        total_width_ts += displacement;
                                        if !is_invisible
                                            && judged < -word_gap
                                            && !current_text.is_empty()
                                            && !current_text.ends_with(' ')
                                        {
                                            current_text.push(' ');
                                        }
                                    }
                                    continue;
                                }
                                Object::Real(n) => {
                                    let n_val = *n;
                                    let displacement = -n_val / 1000.0 * current_font_size;
                                    // The offset as the thresholds judge it:
                                    // itself, or on a return from a sign placed
                                    // behind the high-water mark only the
                                    // travel beyond the mark.
                                    let judged = pen_high_water.judge_offset(
                                        n_val,
                                        total_width_ts,
                                        total_width_ts + displacement,
                                        current_font_size,
                                    );
                                    // A true backtrack puts the pen behind the
                                    // current segment's start — plain positive
                                    // kerning never does.
                                    if n_val > space_threshold
                                        && !current_text.is_empty()
                                        && total_width_ts + displacement < sub_start_width_ts
                                    {
                                        backward_jump = true;
                                    }
                                    if !is_invisible
                                        && judged < -split_gap
                                        && !current_text.is_empty()
                                    {
                                        let (start_ts, end_ts) = sub_run_extent_ts(
                                            options.painted_width && font_info.is_some(),
                                            paint_ts.take(),
                                            sub_start_width_ts,
                                            total_width_ts,
                                        );
                                        sub_items.push((
                                            std::mem::take(&mut current_text),
                                            start_ts,
                                            end_ts,
                                            std::mem::take(&mut current_estimate_ts),
                                            std::mem::take(&mut current_symbol_rewrite),
                                        ));
                                        total_width_ts += displacement;
                                        sub_start_width_ts = total_width_ts;
                                        sub_run_painted = false;
                                    } else {
                                        total_width_ts += displacement;
                                        if !is_invisible
                                            && judged < -word_gap
                                            && !current_text.is_empty()
                                            && !current_text.ends_with(' ')
                                        {
                                            current_text.push(' ');
                                        }
                                    }
                                    continue;
                                }
                                _ => {}
                            }
                            if !sub_run_painted
                                && get_operand_bytes(element).is_some_and(|raw| !raw.is_empty())
                            {
                                sub_start_width_ts = total_width_ts;
                                sub_run_painted = true;
                                if let Some(pending) = pending_word_gaps.take() {
                                    pending.resolve(
                                        &mut items,
                                        &advanced_tm(
                                            &text_matrix,
                                            total_width_ts,
                                            horizontal_scale,
                                        ),
                                        &ctm,
                                    );
                                }
                                // An ActualText span starts at its first
                                // painted glyph too.
                                if suppress_glyph_extraction && actual_text_glyph_tm.is_none() {
                                    actual_text_glyph_tm = Some(advanced_tm(
                                        &text_matrix,
                                        total_width_ts,
                                        horizontal_scale,
                                    ));
                                    actual_text_glyph_rise = Some(text_rise);
                                    actual_text_glyph_font = Some(current_font.clone());
                                    actual_text_glyph_paint = Some(text_paint.clone());
                                    actual_text_glyph_font_size = Some(current_font_size);
                                    actual_text_glyph_scale = Some(horizontal_scale);
                                }
                            }
                            let element_glyphs =
                                shown_glyph_count(get_operand_bytes(element), font_info);
                            let element_start_width_ts = total_width_ts;
                            // The estimate this element would carry without
                            // metrics: its own size, scale, and spacing.
                            let element_estimate_ts = estimated_string_advance_ts(
                                get_operand_bytes(element),
                                font_info,
                                current_font_size
                                    * type3_scales.get(&current_font).copied().unwrap_or(1.0),
                                char_spacing,
                                word_spacing,
                            );
                            if let Some(fi) = font_info {
                                if let Some(raw_bytes) = get_operand_bytes(element) {
                                    total_width_ts += compute_string_width_ts(
                                        raw_bytes,
                                        fi,
                                        current_font_size,
                                        char_spacing,
                                        word_spacing,
                                    );
                                }
                            } else {
                                // No width metrics: the cursor moves by the
                                // estimate the sub-run's box will carry.
                                total_width_ts += element_estimate_ts;
                                current_estimate_ts += element_estimate_ts;
                            }
                            let paint_before = paint_ts;
                            if let Some(raw) =
                                get_operand_bytes(element).filter(|raw| !raw.is_empty())
                            {
                                pen_high_water
                                    .painted(total_width_ts, is_dependent_sign(raw, font_info));
                                paint_ts = Some((
                                    paint_ts.map_or(element_start_width_ts, |(start, _)| start),
                                    total_width_ts,
                                ));
                            }
                            if suppress_glyph_extraction {
                                actual_text_glyph_count += element_glyphs;
                                actual_text_glyphs_measured &= font_info.is_some();
                                actual_text_estimate_ts += element_estimate_ts * horizontal_scale;
                                if element_glyphs > 0 {
                                    let offset_tm = advanced_tm(
                                        &text_matrix,
                                        element_start_width_ts,
                                        horizontal_scale,
                                    );
                                    let combined = multiply_matrices(
                                        &rise_adjusted(&offset_tm, text_rise),
                                        &ctm,
                                    );
                                    let rendered_size =
                                        effective_font_size(current_font_size, &combined)
                                            * type3_scales
                                                .get(&current_font)
                                                .copied()
                                                .unwrap_or(1.0);
                                    actual_text_bounds.include(
                                        scaled_run_geometry(
                                            &combined,
                                            font_info
                                                .map(|_| total_width_ts - element_start_width_ts),
                                            element_estimate_ts,
                                            rendered_size.copysign(current_font_size),
                                            type3_y_flips.contains(&current_font),
                                            horizontal_scale,
                                        ),
                                        horizontal_scale,
                                        current_font_size,
                                        text_rendering_mode,
                                    );
                                }
                                if options.painted_width {
                                    actual_text_painted.include(
                                        element,
                                        font_info,
                                        current_font_size,
                                        char_spacing,
                                        word_spacing,
                                        &advanced_tm(
                                            &text_matrix,
                                            element_start_width_ts,
                                            horizontal_scale,
                                        ),
                                        horizontal_scale,
                                        |code| {
                                            cmap_decisions.without_coverage(|decisions| {
                                                extract_text_from_operand(
                                                    code,
                                                    &current_font,
                                                    font_base_names
                                                        .get(&current_font)
                                                        .map(|s| s.as_str()),
                                                    font_cmaps,
                                                    &font_tounicode_refs,
                                                    &inline_cmaps,
                                                    &font_encodings,
                                                    &encoding_cache,
                                                    decisions,
                                                    &font_widths,
                                                    &font_kinds,
                                                )
                                            })
                                        },
                                    );
                                }
                            }
                            if !is_invisible {
                                if let Some((text, legacy_symbol_rewrite)) =
                                    extract_text_from_operand(
                                        element,
                                        &current_font,
                                        font_base_names.get(&current_font).map(|s| s.as_str()),
                                        font_cmaps,
                                        &font_tounicode_refs,
                                        &inline_cmaps,
                                        &font_encodings,
                                        &encoding_cache,
                                        &mut cmap_decisions,
                                        &font_widths,
                                        &font_kinds,
                                    )
                                {
                                    let mut read_code = |code: &Object| {
                                        cmap_decisions.without_coverage(|decisions| {
                                            extract_text_from_operand(
                                                code,
                                                &current_font,
                                                font_base_names
                                                    .get(&current_font)
                                                    .map(|s| s.as_str()),
                                                font_cmaps,
                                                &font_tounicode_refs,
                                                &inline_cmaps,
                                                &font_encodings,
                                                &encoding_cache,
                                                decisions,
                                                &font_widths,
                                                &font_kinds,
                                            )
                                        })
                                    };
                                    // Spaces are no painted glyphs: a string
                                    // of them paints nothing, and the ones a
                                    // string starts and ends with stay out.
                                    if options.painted_width && !text.is_empty() {
                                        paint_ts = painted_span_ts(
                                            true,
                                            get_operand_bytes(element),
                                            &text,
                                            font_info,
                                            current_font_size,
                                            char_spacing,
                                            word_spacing,
                                            &mut read_code,
                                        )
                                        .map(|(start, end)| {
                                            (
                                                paint_before.map_or(
                                                    element_start_width_ts + start,
                                                    |(first, _)| first,
                                                ),
                                                element_start_width_ts + end,
                                            )
                                        })
                                        .or(paint_before);
                                    }
                                    // A short string with word-gap character
                                    // spacing shows its spaces once the spacing
                                    // after it is taken back: by the positive
                                    // offset that follows it here, or — for the
                                    // array's last string — by where the next
                                    // run starts (see `word_gaps`).
                                    let candidate = get_operand_bytes(element).and_then(|raw| {
                                        word_gap_candidate(
                                            raw,
                                            &text,
                                            font_info,
                                            current_font_size,
                                            char_spacing,
                                            word_spacing,
                                            space_threshold,
                                            &mut read_code,
                                        )
                                    });
                                    let strings_follow =
                                        last_string_index.is_some_and(|last| index < last);
                                    let text = match (candidate, array.get(index + 1)) {
                                        (Some(candidate), Some(next))
                                            if offset_takes_spacing_back(
                                                next,
                                                candidate.trailing_spacing_ts,
                                                current_font_size,
                                            ) =>
                                        {
                                            candidate.spaced_text
                                        }
                                        (Some(candidate), _) if !strings_follow => {
                                            deferred_word_gaps =
                                                Some((current_text.clone(), candidate));
                                            text
                                        }
                                        _ => text,
                                    };
                                    current_text.push_str(&text);
                                    current_symbol_rewrite |= legacy_symbol_rewrite;
                                }
                            }
                        }
                        // Flush remaining text
                        if !is_invisible && !current_text.trim().is_empty() {
                            let (start_ts, end_ts) = sub_run_extent_ts(
                                options.painted_width && font_info.is_some(),
                                paint_ts,
                                sub_start_width_ts,
                                total_width_ts,
                            );
                            sub_items.push((
                                current_text,
                                start_ts,
                                end_ts,
                                current_estimate_ts,
                                current_symbol_rewrite,
                            ));
                        } else if !is_invisible && sub_items.is_empty() && !current_text.is_empty()
                        {
                            // A whitespace-only array is a space run like a
                            // whitespace-only `Tj`: it may be the word space
                            // of the item before it.
                            let offset_tm =
                                advanced_tm(&text_matrix, sub_start_width_ts, horizontal_scale);
                            let combined =
                                multiply_matrices(&rise_adjusted(&offset_tm, text_rise), &ctm);
                            let rendered_size = effective_font_size(current_font_size, &combined)
                                * type3_scales.get(&current_font).copied().unwrap_or(1.0);
                            let geometry = scaled_run_geometry(
                                &combined,
                                font_info.map(|_| total_width_ts - sub_start_width_ts),
                                current_estimate_ts,
                                rendered_size.copysign(current_font_size),
                                type3_y_flips.contains(&current_font),
                                horizontal_scale,
                            );
                            pending_space = PendingSpace::note(
                                pending_space.take(),
                                &items,
                                &geometry,
                                page_num,
                            );
                        }
                        // Emit one TextItem per sub-item
                        if !sub_items.is_empty() {
                            let combined = multiply_matrices(&text_matrix, &ctm);
                            rotation_votes.cast_direction(reading_direction(
                                &combined,
                                current_font_size * horizontal_scale,
                            ));
                            let rendered_size = effective_font_size(current_font_size, &combined)
                                * type3_scales.get(&current_font).copied().unwrap_or(1.0);
                            let base_font = font_base_names
                                .get(&current_font)
                                .map(|s| s.as_str())
                                .unwrap_or(&current_font);
                            let style = font_styles.get(&current_font).copied().unwrap_or_default();
                            let scale_x = (text_matrix[0] * ctm[0] + text_matrix[1] * ctm[2])
                                * horizontal_scale;
                            // Rotated matrices carry no horizontal evidence:
                            // stay neutral unless the advance is x-dominant.
                            let scale_y = (text_matrix[0] * ctm[1] + text_matrix[1] * ctm[3])
                                * horizontal_scale;
                            let horizontal_advance = scale_x.abs() > scale_y.abs();
                            // The op-wide backtrack marker votes once per op —
                            // per-sub-run geometry (mirrored matrices) still
                            // votes per sub-run, symmetric with candidates.
                            let mut op_backtrack_voted = false;
                            for (text, start_w, end_w, estimate_ts, legacy_symbol_rewrite) in
                                &sub_items
                            {
                                let offset_tm =
                                    advanced_tm(&text_matrix, *start_w, horizontal_scale);
                                let combined =
                                    multiply_matrices(&rise_adjusted(&offset_tm, text_rise), &ctm);
                                let geometry = scaled_run_geometry(
                                    &combined,
                                    font_info.map(|_| end_w - start_w),
                                    // A measured sub-run's advance is the `Some`
                                    // above and this fallback goes unused. Without
                                    // metrics the accumulated width IS the sub-run's
                                    // estimate, kerning included — signed, since a
                                    // negative `Tf` size reads backwards; if kerning
                                    // walked it past zero the painted codes' own
                                    // estimate stands.
                                    if font_info.is_some()
                                        || (end_w - start_w != 0.0
                                            && ((end_w - start_w > 0.0) == (*estimate_ts > 0.0)))
                                    {
                                        end_w - start_w
                                    } else if *estimate_ts != 0.0 {
                                        *estimate_ts
                                    } else {
                                        estimated_advance_ts(
                                            text,
                                            current_font_size
                                                * type3_scales
                                                    .get(&current_font)
                                                    .copied()
                                                    .unwrap_or(1.0),
                                        )
                                    },
                                    rendered_size.copysign(current_font_size),
                                    type3_y_flips.contains(&current_font),
                                    horizontal_scale,
                                );
                                if horizontal_advance
                                    && crate::text_utils::is_visual_rtl_candidate(text)
                                {
                                    if scale_x < 0.0 {
                                        rtl_logical_runs.push(items.len());
                                    } else if backward_jump {
                                        if !op_backtrack_voted {
                                            rtl_logical_runs.push(items.len());
                                            op_backtrack_voted = true;
                                        }
                                    } else {
                                        rtl_visual_candidates.push(items.len());
                                        if !crate::text_utils::white_fill_hides(
                                            text_rendering_mode,
                                            fill_is_white,
                                        ) && crate::text_utils::render_mode_paints(
                                            text_rendering_mode,
                                        ) && crate::text_utils::is_visual_rtl_run(text)
                                        {
                                            rtl_visual_runs.push(items.len());
                                        }
                                    }
                                }
                                if let Some(pending) = pending_space.take() {
                                    pending.resolve(&mut items, &geometry, text, rendered_size);
                                }
                                let painted_bold = paintable_fonts.contains(&current_font)
                                    && text_paint.adds_bold(text, rendered_size, base_font, &ctm);
                                let paint = text_paint.run_paint();
                                items.push(TextItem {
                                    text: expand_ligatures(text),
                                    x: geometry.x,
                                    y: geometry.y,
                                    width: geometry.width,
                                    height: geometry.height,
                                    font: crate::extractor::fonts::item_font_name(
                                        &current_font,
                                        base_font,
                                    )
                                    .to_string(),
                                    font_tag: current_font.clone(),
                                    legacy_symbol_rewrite: *legacy_symbol_rewrite,
                                    font_size: rendered_size,
                                    page: page_num,
                                    is_bold: style.bold || painted_bold,
                                    is_italic: style.italic,
                                    font_weight: style.weight,
                                    bold_source: style
                                        .bold_source
                                        .or(painted_bold.then_some(BoldSource::Painted)),
                                    fixed_pitch: style.fixed_pitch,
                                    fill_color: paint.fill_color,
                                    stroke_color: paint.stroke_color,
                                    render_mode: Some(paint.render_mode),
                                    is_underline: false,
                                    is_strikeout: false,
                                    layout_strikeout: false,
                                    rotation: geometry.rotation,
                                    advance_known: geometry.advance_known,
                                    item_type: ItemType::Text,
                                    mcid: current_mcid(&marked_content_stack),
                                    baseline_shift: 0.0,
                                });
                            }
                        }
                        // Always advance the text matrix by the total width —
                        // measured, or estimated for a font without metrics.
                        text_matrix[4] += total_width_ts * horizontal_scale * text_matrix[0];
                        text_matrix[5] += total_width_ts * horizontal_scale * text_matrix[1];
                        // The array's last string was a candidate: the next
                        // run decides, against the pen it left.
                        if let Some((prefix, candidate)) = deferred_word_gaps {
                            if !sub_items.is_empty() {
                                pending_word_gaps = Some(PendingWordGaps::new(
                                    items.len() - 1,
                                    expand_ligatures(&format!("{prefix}{}", candidate.spaced_text)),
                                    &text_matrix,
                                    &ctm,
                                    horizontal_scale,
                                    candidate.trailing_spacing_ts,
                                    current_font_size,
                                ));
                            }
                        }
                    }
                }
            }
            "'" | "\"" => {
                // Outside a text object `"` is ignored, spacing and all, as
                // `Tj` and `TJ` are here; `'` keeps the reading it has
                // always had.
                if op.operator == "\"" && !in_text_block {
                    continue;
                }
                // Move to next line and show text (equivalent to T* then Tj).
                // `aw ac string "` first sets the word and character
                // spacing, as `aw Tw ac Tc` would, and they stay in force;
                // the string is the operator's last operand.
                if op.operator == "\"" && op.operands.len() >= 3 {
                    word_spacing = get_number(&op.operands[0]).unwrap_or(word_spacing);
                    char_spacing = get_number(&op.operands[1]).unwrap_or(char_spacing);
                }
                let show_operand = op.operands.last();
                let tl = if text_leading != 0.0 {
                    text_leading
                } else {
                    current_font_size * 1.2
                };
                line_matrix[4] += (-tl) * line_matrix[2];
                line_matrix[5] += (-tl) * line_matrix[3];
                text_matrix = line_matrix;
                // A new line never continues a wide-spaced boundary string;
                // the geometry says so. An empty show decides nothing.
                if show_operand
                    .and_then(get_operand_bytes)
                    .is_some_and(|raw| !raw.is_empty())
                {
                    if let Some(pending) = pending_word_gaps.take() {
                        pending.resolve(&mut items, &text_matrix, &ctm);
                    }
                }
                // Capture first-glyph position for ActualText AFTER the
                // line move — the BDC-entry matrix is on the previous line.
                if suppress_glyph_extraction
                    && actual_text_glyph_tm.is_none()
                    && show_operand
                        .and_then(get_operand_bytes)
                        .is_some_and(|raw| !raw.is_empty())
                {
                    actual_text_glyph_tm = Some(text_matrix);
                    actual_text_glyph_rise = Some(text_rise);
                    actual_text_glyph_font = Some(current_font.clone());
                    actual_text_glyph_paint = Some(text_paint.clone());
                    actual_text_glyph_font_size = Some(current_font_size);
                    actual_text_glyph_scale = Some(horizontal_scale);
                }
                if suppress_glyph_extraction {
                    actual_text_glyph_count += shown_glyph_count(
                        show_operand.and_then(get_operand_bytes),
                        font_widths.get(&current_font),
                    );
                    actual_text_glyphs_measured &= font_widths.contains_key(&current_font);
                    actual_text_estimate_ts += estimated_string_advance_ts(
                        show_operand.and_then(get_operand_bytes),
                        font_widths.get(&current_font),
                        current_font_size * type3_scales.get(&current_font).copied().unwrap_or(1.0),
                        char_spacing,
                        word_spacing,
                    ) * horizontal_scale;
                }
                // Advance width, as for Tj — without it the item stays
                // zero-width and geometric underline/strikeout detection
                // rejects it (`is_underline_candidate` needs width > 0).
                let w_ts_opt = font_widths.get(&current_font).and_then(|fi| {
                    show_operand.and_then(get_operand_bytes).map(|raw| {
                        compute_string_width_ts(
                            raw,
                            fi,
                            current_font_size,
                            char_spacing,
                            word_spacing,
                        )
                    })
                });
                let glyph_count = shown_glyph_count(
                    show_operand.and_then(get_operand_bytes),
                    font_widths.get(&current_font),
                );
                let em_ts =
                    current_font_size * type3_scales.get(&current_font).copied().unwrap_or(1.0);
                let estimate_ts = estimated_string_advance_ts(
                    show_operand.and_then(get_operand_bytes),
                    font_widths.get(&current_font),
                    em_ts,
                    char_spacing,
                    word_spacing,
                );
                if suppress_glyph_extraction && glyph_count > 0 {
                    let combined = multiply_matrices(&rise_adjusted(&text_matrix, text_rise), &ctm);
                    let rendered_size = effective_font_size(current_font_size, &combined)
                        * type3_scales.get(&current_font).copied().unwrap_or(1.0);
                    actual_text_bounds.include(
                        scaled_run_geometry(
                            &combined,
                            w_ts_opt,
                            estimate_ts,
                            rendered_size.copysign(current_font_size),
                            type3_y_flips.contains(&current_font),
                            horizontal_scale,
                        ),
                        horizontal_scale,
                        current_font_size,
                        text_rendering_mode,
                    );
                }
                if let Some(shown) = show_operand.filter(|_| suppress_glyph_extraction) {
                    if options.painted_width {
                        actual_text_painted.include(
                            shown,
                            font_widths.get(&current_font),
                            current_font_size,
                            char_spacing,
                            word_spacing,
                            &text_matrix,
                            horizontal_scale,
                            |code| {
                                cmap_decisions.without_coverage(|decisions| {
                                    extract_text_from_operand(
                                        code,
                                        &current_font,
                                        font_base_names.get(&current_font).map(|s| s.as_str()),
                                        font_cmaps,
                                        &font_tounicode_refs,
                                        &inline_cmaps,
                                        &font_encodings,
                                        &encoding_cache,
                                        decisions,
                                        &font_widths,
                                        &font_kinds,
                                    )
                                })
                            },
                        );
                    }
                }
                if text_rendering_mode == 3
                    && !include_invisible
                    && show_operand
                        .and_then(get_operand_bytes)
                        .is_some_and(|raw| !raw.is_empty())
                {
                    skipped_invisible = true;
                }
                if let Some(show_operand) = show_operand.filter(|_| {
                    !((text_rendering_mode == 3 && !include_invisible) || suppress_glyph_extraction)
                }) {
                    if let Some((text, legacy_symbol_rewrite)) = extract_text_from_operand(
                        show_operand,
                        &current_font,
                        font_base_names.get(&current_font).map(|s| s.as_str()),
                        font_cmaps,
                        &font_tounicode_refs,
                        &inline_cmaps,
                        &font_encodings,
                        &encoding_cache,
                        &mut cmap_decisions,
                        &font_widths,
                        &font_kinds,
                    ) {
                        let combined =
                            multiply_matrices(&rise_adjusted(&text_matrix, text_rise), &ctm);
                        let rendered_size = effective_font_size(current_font_size, &combined)
                            * type3_scales.get(&current_font).copied().unwrap_or(1.0);
                        let (run_combined, run_ts) = match painted_span_ts(
                            options.painted_width,
                            get_operand_bytes(show_operand),
                            &text,
                            font_widths.get(&current_font),
                            current_font_size,
                            char_spacing,
                            word_spacing,
                            |code| {
                                cmap_decisions.without_coverage(|decisions| {
                                    extract_text_from_operand(
                                        code,
                                        &current_font,
                                        font_base_names.get(&current_font).map(|s| s.as_str()),
                                        font_cmaps,
                                        &font_tounicode_refs,
                                        &inline_cmaps,
                                        &font_encodings,
                                        &encoding_cache,
                                        decisions,
                                        &font_widths,
                                        &font_kinds,
                                    )
                                })
                            },
                        ) {
                            Some(painted_ts) => painted_run(
                                painted_ts,
                                &text_matrix,
                                text_rise,
                                &ctm,
                                horizontal_scale,
                            ),
                            None => (combined, w_ts_opt),
                        };
                        let geometry = scaled_run_geometry(
                            &run_combined,
                            run_ts,
                            if glyph_count > 0 {
                                estimate_ts
                            } else {
                                estimated_advance_ts(&text, em_ts)
                            },
                            rendered_size.copysign(current_font_size),
                            type3_y_flips.contains(&current_font),
                            horizontal_scale,
                        );
                        if text.trim().is_empty() {
                            pending_space = PendingSpace::note(
                                pending_space.take(),
                                &items,
                                &geometry,
                                page_num,
                            );
                        } else {
                            if let Some(pending) = pending_space.take() {
                                pending.resolve(&mut items, &geometry, &text, rendered_size);
                            }
                            rotation_votes.cast_direction(reading_direction(
                                &combined,
                                current_font_size * horizontal_scale,
                            ));
                            let base_font = font_base_names
                                .get(&current_font)
                                .map(|s| s.as_str())
                                .unwrap_or(&current_font);
                            let style = font_styles.get(&current_font).copied().unwrap_or_default();
                            if crate::text_utils::is_visual_rtl_candidate(&text)
                                && combined[0].abs() > combined[1].abs()
                            {
                                if combined[0] * horizontal_scale > 0.0 {
                                    rtl_visual_candidates.push(items.len());
                                    if !crate::text_utils::white_fill_hides(
                                        text_rendering_mode,
                                        fill_is_white,
                                    ) && crate::text_utils::render_mode_paints(
                                        text_rendering_mode,
                                    ) && crate::text_utils::is_visual_rtl_run(&text)
                                    {
                                        rtl_visual_runs.push(items.len());
                                    }
                                } else {
                                    rtl_logical_runs.push(items.len());
                                }
                            }
                            let painted_bold = paintable_fonts.contains(&current_font)
                                && text_paint.adds_bold(&text, rendered_size, base_font, &ctm);
                            let paint = text_paint.run_paint();
                            items.push(TextItem {
                                text: expand_ligatures(&text),
                                x: geometry.x,
                                y: geometry.y,
                                width: geometry.width,
                                height: geometry.height,
                                font: crate::extractor::fonts::item_font_name(
                                    &current_font,
                                    base_font,
                                )
                                .to_string(),
                                font_tag: current_font.clone(),
                                legacy_symbol_rewrite,
                                font_size: rendered_size,
                                page: page_num,
                                is_bold: style.bold || painted_bold,
                                is_italic: style.italic,
                                font_weight: style.weight,
                                bold_source: style
                                    .bold_source
                                    .or(painted_bold.then_some(BoldSource::Painted)),
                                fixed_pitch: style.fixed_pitch,
                                fill_color: paint.fill_color,
                                stroke_color: paint.stroke_color,
                                render_mode: Some(paint.render_mode),
                                is_underline: false,
                                is_strikeout: false,
                                layout_strikeout: false,
                                rotation: geometry.rotation,
                                advance_known: geometry.advance_known,
                                item_type: ItemType::Text,
                                mcid: current_mcid(&marked_content_stack),
                                baseline_shift: 0.0,
                            });
                            // A short string with word-gap character spacing
                            // shows its spaces once the next run proves the
                            // spacing after it was taken back (see `word_gaps`).
                            pending_word_gaps = get_operand_bytes(show_operand).and_then(|raw| {
                                PendingWordGaps::for_shown_string(
                                    items.len() - 1,
                                    raw,
                                    &text,
                                    font_widths.get(&current_font),
                                    current_font_size,
                                    char_spacing,
                                    word_spacing,
                                    &advanced_tm(
                                        &text_matrix,
                                        w_ts_opt.unwrap_or(estimate_ts),
                                        horizontal_scale,
                                    ),
                                    &ctm,
                                    horizontal_scale,
                                    |code| {
                                        cmap_decisions.without_coverage(|decisions| {
                                            extract_text_from_operand(
                                                code,
                                                &current_font,
                                                font_base_names
                                                    .get(&current_font)
                                                    .map(|s| s.as_str()),
                                                font_cmaps,
                                                &font_tounicode_refs,
                                                &inline_cmaps,
                                                &font_encodings,
                                                &encoding_cache,
                                                decisions,
                                                &font_widths,
                                                &font_kinds,
                                            )
                                        })
                                    },
                                )
                            });
                        }
                    }
                }
                // Advance regardless of visibility so later show-text
                // operators on the same line stay positioned (as for Tj).
                let cursor_ts = w_ts_opt.unwrap_or(estimate_ts);
                text_matrix[4] += cursor_ts * horizontal_scale * text_matrix[0];
                text_matrix[5] += cursor_ts * horizontal_scale * text_matrix[1];
            }
            "Do" => {
                // XObject invocation - could be an image or form. Neither
                // continues a wide-spaced boundary string: what a form paints
                // belongs to its own stream, an image to no text at all.
                pending_word_gaps = None;
                if !op.operands.is_empty() {
                    if let Ok(name) = op.operands[0].as_name() {
                        let xobj_name = String::from_utf8_lossy(name).to_string();

                        if let Some(xobj_type) = xobjects.get(&xobj_name) {
                            match xobj_type {
                                XObjectType::Image => {
                                    // Emit a positional placeholder for the image
                                    // so downstream consumers (layout-aware
                                    // pipelines, figure-OCR routers) can locate
                                    // raster figures without parsing the PDF
                                    // again. The text field carries the
                                    // XObject resource name in the legacy
                                    // `[Image: Im0]` format that the markdown
                                    // emitter already recognizes.
                                    let (x, y, width, height) = image_bbox_from_ctm(&ctm);
                                    items.push(TextItem {
                                        text: format!("[Image: {}]", xobj_name),
                                        x,
                                        y,
                                        width,
                                        height,
                                        font: String::new(),
                                        font_tag: String::new(),
                                        legacy_symbol_rewrite: false,
                                        font_size: 0.0,
                                        page: page_num,
                                        is_bold: false,
                                        is_italic: false,
                                        font_weight: None,
                                        bold_source: None,
                                        fixed_pitch: None,
                                        fill_color: None,
                                        stroke_color: None,
                                        render_mode: None,
                                        is_underline: false,
                                        is_strikeout: false,
                                        layout_strikeout: false,
                                        rotation: 0.0,
                                        advance_known: true,
                                        item_type: ItemType::Image,
                                        mcid: current_mcid(&marked_content_stack),
                                        baseline_shift: 0.0,
                                    });
                                }
                                XObjectType::Form(form_id) => {
                                    // Extract text from Form XObject
                                    let mut form_runs = Vec::new();
                                    extract_form_xobject_text(
                                        doc,
                                        *form_id,
                                        page_num,
                                        font_cmaps,
                                        &ctm,
                                        include_invisible,
                                        options.painted_width,
                                        text_rendering_mode,
                                        text_rise,
                                        horizontal_scale,
                                        text_paint.clone(),
                                        fill_is_white,
                                        &mut cmap_decisions,
                                        style_cache,
                                        form_budget,
                                    )
                                    .append_into(
                                        &mut items,
                                        &mut item_coverage,
                                        &mut rtl_visual_candidates,
                                        &mut rtl_logical_runs,
                                        &mut rtl_visual_runs,
                                        &mut form_runs,
                                        &mut skipped_invisible,
                                    );
                                    // Form runs vote on page rotation like
                                    // page-stream runs — once per show
                                    // operator, as one TJ can split into
                                    // several items. Print-to-PDF producers
                                    // route the whole page through one form,
                                    // and a rotated page drawn that way must
                                    // be turned like any other.
                                    for rotation in form_runs {
                                        rotation_votes.cast_rotation(rotation);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            "BMC" => {
                // Begin Marked Content (no properties)
                marked_content_stack.push(MarkedContentEntry {
                    actual_text: None,
                    mcid: None,
                });
            }
            "BDC" => {
                // Begin Marked Content with properties — extract ActualText and MCID
                let mut actual_text: Option<String> = None;
                let mut mcid: Option<i64> = None;
                if op.operands.len() >= 2 {
                    let dict = match &op.operands[1] {
                        Object::Dictionary(d) => Some(d.clone()),
                        Object::Reference(id) => doc.get_dictionary(*id).ok().cloned(),
                        _ => None,
                    };
                    if let Some(d) = dict {
                        if let Ok(val) = d.get(b"ActualText") {
                            actual_text = match val {
                                Object::String(bytes, _) => Some(decode_text_string(bytes)),
                                _ => None,
                            };
                            // An ActualText holding the replacement character
                            // is not a transcription: InDesign writes tab
                            // leaders as U+0009 followed by one U+FFFD per
                            // dot. The painted glyphs decode better than that.
                            if actual_text
                                .as_deref()
                                .is_some_and(|text| text.contains('\u{FFFD}'))
                            {
                                log::debug!(
                                    "ActualText contains U+FFFD; decoding the glyphs instead"
                                );
                                actual_text = None;
                            }
                        }
                        if let Ok(Object::Integer(id)) = d.get(b"MCID") {
                            mcid = Some(*id);
                        }
                    }
                }
                if actual_text.is_some() {
                    suppress_glyph_extraction = true;
                    actual_text_start_tm = Some(text_matrix);
                    actual_text_start_scale = horizontal_scale;
                    actual_text_glyph_scale = None;
                    actual_text_start_rise = text_rise;
                    actual_text_glyph_tm = None; // reset — will be captured at first Tj/TJ
                    actual_text_glyph_rise = None;
                    actual_text_glyph_font = None;
                    actual_text_glyph_paint = None;
                    actual_text_glyph_font_size = None;
                    actual_text_glyphs_measured = true;
                    actual_text_estimate_ts = 0.0;
                    actual_text_glyph_count = 0;
                    actual_text_bounds = ActualTextBounds::default();
                    actual_text_painted = ActualTextPaint::default();
                }
                marked_content_stack.push(MarkedContentEntry { actual_text, mcid });
            }
            "EMC" => {
                // End Marked Content — emit ActualText item with correct width
                if let Some(entry) = marked_content_stack.pop() {
                    if let Some(at) = entry.actual_text {
                        // Use the first-glyph position (if available) instead of the
                        // BDC-entry position. Td operators between BDC and the first
                        // Tj may have moved the text position to the correct line —
                        // the BDC-entry position can be on the previous line.
                        let glyph_tm = actual_text_glyph_tm.take();
                        let glyph_rise = actual_text_glyph_rise.take();
                        let entry_tm = actual_text_start_tm.take();
                        if let Some(start_tm) = glyph_tm.or(entry_tm) {
                            let (start_tm, end_tm) = std::mem::take(&mut actual_text_painted)
                                .0
                                .filter(|_| actual_text_glyphs_measured)
                                .unwrap_or((start_tm, text_matrix));
                            let rise = glyph_rise.unwrap_or(actual_text_start_rise);
                            let combined = multiply_matrices(&rise_adjusted(&start_tm, rise), &ctm);
                            // The font and `Tf` size in force when the span's
                            // first glyph was painted decide its size, its turn,
                            // and its vote — not whatever `Tf` selected before EMC.
                            let paint_font = actual_text_glyph_font
                                .take()
                                .unwrap_or_else(|| current_font.clone());
                            let paint_size = actual_text_glyph_font_size
                                .take()
                                .unwrap_or(current_font_size);
                            // So does the paint: the item reports the colours
                            // and render mode its first glyph was shown with,
                            // and weight added by painting is read from the
                            // same state, so paint set later in the span
                            // changes neither.
                            let glyph_paint = actual_text_glyph_paint
                                .take()
                                .unwrap_or_else(|| text_paint.clone());
                            let paint = glyph_paint.run_paint();
                            let rendered_size = effective_font_size(paint_size, &combined)
                                * type3_scales.get(&paint_font).copied().unwrap_or(1.0);
                            // Advance in text-space units: the text matrix
                            // travelled from `start_tm` along its own x axis.
                            // Project the displacement onto that axis — a
                            // rotated run advances through tm[5], and a
                            // scaled matrix ([12 0 0 12] with `/F 1 Tf`)
                            // carries the scale in tm[0], so the raw tm[4]
                            // delta is neither the advance nor device width.
                            // Without width metrics the matrix only moved by
                            // this parser's own estimate, so the displacement
                            // is no measurement. The fonts that painted the
                            // glyphs decide — all of them — not one selected
                            // after them; a span that painted nothing has only
                            // its displacement.
                            let advance_ts =
                                if actual_text_glyph_count > 0 && !actual_text_glyphs_measured {
                                    None
                                } else {
                                    let dx = end_tm[4] - start_tm[4];
                                    let dy = end_tm[5] - start_tm[5];
                                    let axis_len_sq =
                                        start_tm[0] * start_tm[0] + start_tm[1] * start_tm[1];
                                    if axis_len_sq > f32::EPSILON {
                                        Some((dx * start_tm[0] + dy * start_tm[1]) / axis_len_sq)
                                    } else {
                                        None
                                    }
                                };
                            // The cursor displacement and accumulated estimate
                            // already include each painted run's Tz. Only its
                            // sign is needed here to preserve glyph orientation.
                            let paint_scale = actual_text_glyph_scale
                                .take()
                                .unwrap_or(actual_text_start_scale);
                            let reflection = if paint_scale < 0.0 { -1.0 } else { 1.0 };
                            let mut geometry = scaled_run_geometry(
                                &combined,
                                advance_ts.map(|advance| advance * reflection),
                                // Size the estimate from what was painted, each
                                // run at its own size and spacing; the
                                // replacement text is only what gets emitted.
                                actual_text_estimate_ts * reflection,
                                rendered_size.copysign(paint_size),
                                type3_y_flips.contains(&paint_font),
                                reflection,
                            );
                            actual_text_bounds.apply_to(&mut geometry);
                            if !at.trim().is_empty() {
                                rotation_votes.cast_direction(reading_direction(
                                    &combined,
                                    paint_size * paint_scale,
                                ));
                                let base_font = font_base_names
                                    .get(&current_font)
                                    .map(|s| s.as_str())
                                    .unwrap_or(&current_font);
                                let style =
                                    font_styles.get(&current_font).copied().unwrap_or_default();
                                logical_text_items.push(items.len());
                                // The span's own glyphs were left out as they
                                // were painted; the paint that made them
                                // heavier is read now, from the paint state
                                // its first glyph was shown with, for the font
                                // that painted them and only when some glyph
                                // was painted. The replacement is the text the
                                // item carries, so it stands in for the glyphs
                                // in the check for alphanumeric content; a
                                // symbol face is ruled out by the painting
                                // font's name.
                                let paint_base_font = font_base_names
                                    .get(&paint_font)
                                    .map(|s| s.as_str())
                                    .unwrap_or(&paint_font);
                                let painted_bold = actual_text_glyph_count > 0
                                    && paintable_fonts.contains(&paint_font)
                                    && glyph_paint.adds_bold(
                                        &at,
                                        rendered_size,
                                        paint_base_font,
                                        &ctm,
                                    );
                                items.push(TextItem {
                                    text: expand_ligatures(&at),
                                    x: geometry.x,
                                    y: geometry.y,
                                    width: geometry.width,
                                    height: geometry.height,
                                    font: crate::extractor::fonts::item_font_name(
                                        &current_font,
                                        base_font,
                                    )
                                    .to_string(),
                                    font_tag: current_font.clone(),
                                    legacy_symbol_rewrite: false,
                                    font_size: rendered_size,
                                    page: page_num,
                                    is_bold: style.bold || painted_bold,
                                    is_italic: style.italic,
                                    font_weight: style.weight,
                                    bold_source: style
                                        .bold_source
                                        .or(painted_bold.then_some(BoldSource::Painted)),
                                    fixed_pitch: style.fixed_pitch,
                                    fill_color: paint.fill_color,
                                    stroke_color: paint.stroke_color,
                                    render_mode: Some(paint.render_mode),
                                    is_underline: false,
                                    is_strikeout: false,
                                    layout_strikeout: false,
                                    rotation: geometry.rotation,
                                    advance_known: geometry.advance_known,
                                    item_type: ItemType::Text,
                                    mcid: entry
                                        .mcid
                                        .or_else(|| current_mcid(&marked_content_stack)),
                                    baseline_shift: 0.0,
                                });
                            }
                        }
                        suppress_glyph_extraction =
                            marked_content_stack.iter().any(|e| e.actual_text.is_some());
                    }
                }
            }
            "re" => {
                // Rectangle operator: collect for table-grid detection
                if op.operands.len() >= 4 {
                    let rx = get_number(&op.operands[0]).unwrap_or(0.0);
                    let ry = get_number(&op.operands[1]).unwrap_or(0.0);
                    let rw = get_number(&op.operands[2]).unwrap_or(0.0);
                    let rh = get_number(&op.operands[3]).unwrap_or(0.0);
                    // Transform origin to device space
                    let x_dev = rx * ctm[0] + ry * ctm[2] + ctm[4];
                    let y_dev = rx * ctm[1] + ry * ctm[3] + ctm[5];
                    let w_dev = rw * ctm[0];
                    let h_dev = rh * ctm[3];
                    let rect = PdfRect {
                        x: x_dev,
                        y: y_dev,
                        width: w_dev,
                        height: h_dev,
                        page: page_num,
                    };
                    // Underline detection must only see rects that are
                    // actually painted — a `re` used purely as a clip path
                    // (`re W n`) or discarded (`re n`) draws nothing. Hold
                    // the rect as pending until a paint operator confirms it.
                    pending_re_rects.push(rect.clone());
                    rects.push(rect);
                }
            }
            // ── Path construction operators ──────────────────────
            "m" => {
                // moveto: start a new subpath
                if op.operands.len() >= 2 {
                    let px = get_number(&op.operands[0]).unwrap_or(0.0);
                    let py = get_number(&op.operands[1]).unwrap_or(0.0);
                    path_subpath_start = Some((px, py));
                    path_current = Some((px, py));
                }
            }
            "l" => {
                // lineto: add segment from current point
                if op.operands.len() >= 2 {
                    if let Some((cx, cy)) = path_current {
                        let px = get_number(&op.operands[0]).unwrap_or(0.0);
                        let py = get_number(&op.operands[1]).unwrap_or(0.0);
                        pending_lines.push((cx, cy, px, py));
                        path_current = Some((px, py));
                    }
                }
            }
            "h" => {
                // closepath: segment back to subpath start
                if let (Some((cx, cy)), Some((sx, sy))) = (path_current, path_subpath_start) {
                    if (cx - sx).abs() > 0.01 || (cy - sy).abs() > 0.01 {
                        pending_lines.push((cx, cy, sx, sy));
                    }
                    path_current = path_subpath_start;
                }
                // Save completed subpath for f/f* rect extraction and clear pending_lines.
                // The W/W* handler reads from pending_subpaths (last entry) instead.
                if !pending_lines.is_empty() {
                    pending_subpaths.push(std::mem::take(&mut pending_lines));
                }
            }
            // ── Path painting operators ──────────────────────────
            "S" | "s" => {
                // stroke / close-and-stroke: emit pending lines
                if op.operator == "s" {
                    // close first
                    if let (Some((cx, cy)), Some((sx, sy))) = (path_current, path_subpath_start) {
                        if (cx - sx).abs() > 0.01 || (cy - sy).abs() > 0.01 {
                            pending_lines.push((cx, cy, sx, sy));
                        }
                    }
                }
                for (x1, y1, x2, y2) in pending_lines.drain(..) {
                    let (x1d, y1d) = transform_path_point(x1, y1, &ctm);
                    let (x2d, y2d) = transform_path_point(x2, y2, &ctm);
                    lines.push(PdfLine {
                        x1: x1d,
                        y1: y1d,
                        x2: x2d,
                        y2: y2d,
                    });
                    underline_lines.push(UnderlineLine {
                        x1: x1d,
                        y1: y1d,
                        x2: x2d,
                        y2: y2d,
                        stroke_width: transformed_stroke_width(line_width, &ctm, x1, y1, x2, y2),
                        page: page_num,
                    });
                }
                painted_rects.append(&mut pending_re_rects);
                pending_subpaths.clear();
                path_subpath_start = None;
                path_current = None;
            }
            "B" | "B*" | "b" | "b*" => {
                // fill+stroke: emit lines AND clear state
                if op.operator == "b" || op.operator == "b*" {
                    // close first
                    if let (Some((cx, cy)), Some((sx, sy))) = (path_current, path_subpath_start) {
                        if (cx - sx).abs() > 0.01 || (cy - sy).abs() > 0.01 {
                            pending_lines.push((cx, cy, sx, sy));
                        }
                    }
                }
                for (x1, y1, x2, y2) in pending_lines.drain(..) {
                    let (x1d, y1d) = transform_path_point(x1, y1, &ctm);
                    let (x2d, y2d) = transform_path_point(x2, y2, &ctm);
                    lines.push(PdfLine {
                        x1: x1d,
                        y1: y1d,
                        x2: x2d,
                        y2: y2d,
                    });
                    underline_lines.push(UnderlineLine {
                        x1: x1d,
                        y1: y1d,
                        x2: x2d,
                        y2: y2d,
                        stroke_width: transformed_stroke_width(line_width, &ctm, x1, y1, x2, y2),
                        page: page_num,
                    });
                }
                painted_rects.append(&mut pending_re_rects);
                pending_subpaths.clear();
                path_subpath_start = None;
                path_current = None;
            }
            "f" | "F" | "f*" => {
                // fill-only: extract axis-aligned rects from completed subpaths
                // Also check any un-closed segments still in pending_lines
                if !pending_lines.is_empty() {
                    pending_subpaths.push(std::mem::take(&mut pending_lines));
                }
                for subpath in pending_subpaths.drain(..) {
                    // Synthesize closing segment if only 3 segments
                    let mut segs = subpath;
                    if segs.len() == 3 {
                        let (x0, y0, _, _) = segs[0];
                        let (_, _, ex, ey) = segs[2];
                        if (ex - x0).abs() > 0.01 || (ey - y0).abs() > 0.01 {
                            segs.push((ex, ey, x0, y0));
                        }
                    }
                    if segs.len() == 4 {
                        let mut xs = Vec::with_capacity(8);
                        let mut ys = Vec::with_capacity(8);
                        for &(x1, y1, x2, y2) in &segs {
                            xs.push(x1);
                            xs.push(x2);
                            ys.push(y1);
                            ys.push(y2);
                        }
                        let min_x = xs.iter().copied().fold(f32::INFINITY, f32::min);
                        let max_x = xs.iter().copied().fold(f32::NEG_INFINITY, f32::max);
                        let min_y = ys.iter().copied().fold(f32::INFINITY, f32::min);
                        let max_y = ys.iter().copied().fold(f32::NEG_INFINITY, f32::max);
                        let w = max_x - min_x;
                        let h = max_y - min_y;
                        let eps: f32 = 0.5;
                        let axis_aligned = xs
                            .iter()
                            .all(|&x| (x - min_x).abs() < eps || (x - max_x).abs() < eps)
                            && ys
                                .iter()
                                .all(|&y| (y - min_y).abs() < eps || (y - max_y).abs() < eps);
                        if axis_aligned && w > 1.0 && h > 1.0 {
                            let x_dev = min_x * ctm[0] + min_y * ctm[2] + ctm[4];
                            let y_dev = min_x * ctm[1] + min_y * ctm[3] + ctm[5];
                            let w_dev = w * ctm[0];
                            let h_dev = h * ctm[3];
                            fill_rects.push(PdfRect {
                                x: x_dev,
                                y: y_dev,
                                width: w_dev,
                                height: h_dev,
                                page: page_num,
                            });
                        }
                    }
                }
                painted_rects.append(&mut pending_re_rects);
                pending_lines.clear();
                path_subpath_start = None;
                path_current = None;
            }
            "W" | "W*" => {
                // Clip operator: check if pending path forms an axis-aligned rectangle.
                // Many PDFs define table cells as clipping paths instead of stroked rects.
                // After `h` closes a subpath, pending_lines is cleared and the subpath
                // is saved to pending_subpaths. Read from the last subpath entry.
                let mut segs: Vec<(f32, f32, f32, f32)> = if pending_lines.is_empty() {
                    pending_subpaths.last().cloned().unwrap_or_default()
                } else {
                    pending_lines.clone()
                };
                // If only 3 segments, synthesize closing segment back to subpath start
                if segs.len() == 3 {
                    if let Some((sx, sy)) = path_subpath_start {
                        let (_, _, ex, ey) = segs[2];
                        if (ex - sx).abs() > 0.01 || (ey - sy).abs() > 0.01 {
                            segs.push((ex, ey, sx, sy));
                        }
                    }
                }
                if segs.len() == 4 {
                    // Collect all endpoints and compute bounding box
                    let mut xs = Vec::with_capacity(8);
                    let mut ys = Vec::with_capacity(8);
                    for &(x1, y1, x2, y2) in &segs {
                        xs.push(x1);
                        xs.push(x2);
                        ys.push(y1);
                        ys.push(y2);
                    }
                    let min_x = xs.iter().copied().fold(f32::INFINITY, f32::min);
                    let max_x = xs.iter().copied().fold(f32::NEG_INFINITY, f32::max);
                    let min_y = ys.iter().copied().fold(f32::INFINITY, f32::min);
                    let max_y = ys.iter().copied().fold(f32::NEG_INFINITY, f32::max);
                    let w = max_x - min_x;
                    let h = max_y - min_y;
                    // Verify all points lie on bounding box edges (axis-aligned rectangle)
                    let eps: f32 = 0.5;
                    let axis_aligned = xs
                        .iter()
                        .all(|&x| (x - min_x).abs() < eps || (x - max_x).abs() < eps)
                        && ys
                            .iter()
                            .all(|&y| (y - min_y).abs() < eps || (y - max_y).abs() < eps);
                    if axis_aligned && w > 1.0 && h > 1.0 {
                        // Transform to device space using CTM (same as `re` handler)
                        let x_dev = min_x * ctm[0] + min_y * ctm[2] + ctm[4];
                        let y_dev = min_x * ctm[1] + min_y * ctm[3] + ctm[5];
                        let w_dev = w * ctm[0];
                        let h_dev = h * ctm[3];
                        clip_rects.push(PdfRect {
                            x: x_dev,
                            y: y_dev,
                            width: w_dev,
                            height: h_dev,
                            page: page_num,
                        });
                    }
                }
                // Do NOT clear pending_lines — the following `n` does that
            }
            "n" => {
                // end path (no-op): discard — including any `re` rects that
                // were only ever part of a clip path (`re W n`), which draw
                // no ink and must not feed underline detection.
                pending_re_rects.clear();
                pending_lines.clear();
                pending_subpaths.clear();
                path_subpath_start = None;
                path_current = None;
            }
            _ => {}
        }
    }

    if form_budget.was_truncated() {
        log::warn!(
            "page {page_num}: Form XObject expansion truncated (invocation or operation budget reached); nested form text may be incomplete"
        );
    }

    // Underline detection reads only painted ink: `re` rects confirmed by
    // a paint operator plus filled-subpath rects — never clip-only rects,
    // which draw nothing.
    let mut underline_rects = painted_rects;
    underline_rects.extend(fill_rects.iter().cloned());

    // Only use clip/fill rects when no `re` rects exist on this page.
    // Clip rects take priority over fill rects, but first we deduplicate
    // them: some PDFs wrap every text block in a full-page W* clip path,
    // producing thousands of identical rects that yield a degenerate grid.
    // After dedup, if too few unique clip rects remain we fall through to
    // fill rects (explicitly drawn visible rectangles).
    //
    // When fill rects substantially outnumber clip rects, the clips are
    // typically section-level wrappers and the fills are the actual table
    // cell backgrounds (e.g. shaded-header tables drawn with `m`/`l`/`h`/`f*`
    // sequences). In that case, prefer fills.
    if rects.is_empty() {
        dedup_rects(&mut clip_rects);
        let prefer_fills = !fill_rects.is_empty() && fill_rects.len() >= clip_rects.len() * 3;
        if prefer_fills {
            rects = fill_rects;
        } else if clip_rects.len() >= 4 {
            rects = clip_rects;
        } else if !fill_rects.is_empty() {
            rects = fill_rects;
        } else if !clip_rects.is_empty() {
            rects = clip_rects;
        }
    }

    item_clips.resize(items.len(), shown_clip);
    attach_run_coverage(&mut item_coverage, items.len(), || {
        cmap_decisions.take_run_coverage()
    });
    // The coverage of show operators no item followed — a trailing run of
    // blank codes, of codes that read as nothing — has no item to travel
    // with; it is kept as a run without a position (see `RunCoverage`).
    let unplaced_coverage = cmap_decisions.take_run_coverage();

    // Decide the storage order of the page's RTL runs while candidate
    // indexes are still valid; merge_text_items below reads visual-order
    // lines back into logical order as it merges them.
    // Runs painted wholly outside their clip are left out below; they are
    // not on the page, so they do not say how its right-to-left runs are
    // stored either — neither as walk candidates nor as logical- or
    // visual-storage votes.
    let (rtl_visual_candidates, rtl_logical_ops, rtl_visual_ops) = {
        let on_page = |index: usize| {
            !super::clip_boundaries::excluded_by_clip(&items[index], item_clips[index])
        };
        (
            rtl_visual_candidates
                .iter()
                .copied()
                .filter(|&index| on_page(index))
                .collect::<Vec<usize>>(),
            rtl_logical_runs
                .iter()
                .filter(|&&index| on_page(index))
                .count() as u32,
            rtl_visual_runs
                .iter()
                .filter(|&&index| on_page(index))
                .count() as u32,
        )
    };
    let visual_rtl = crate::text_utils::fix_visual_order_rtl(
        &mut items,
        &rtl_visual_candidates,
        rtl_logical_ops,
        rtl_visual_ops,
        &logical_text_items,
    );

    // Runs painted wholly outside the rectangular clip in force when they
    // were shown are invisible on the rendered page: labels a charting
    // library parks off its plot area, content the producer cropped away.
    // Leave them out so they cannot leak into the surrounding text. Unlike
    // render-mode-3 text they transcribe nothing that is visible, so
    // `include_invisible` does not bring them back and they do not count
    // towards `skipped_invisible`: a page whose every run is clipped away
    // reports no text, like an image-only page. After the RTL fix, which
    // indexes items; before the rotation correction, which moves them out
    // of the clip's frame.
    // Which runs carry a producer's ActualText replacement rather than their
    // glyphs' decoding, parallel to the items like their clips: the merge
    // must not read such a run's characters as its glyphs.
    let mut replaced_text = vec![false; items.len()];
    for &index in &logical_text_items {
        if let Some(flag) = replaced_text.get_mut(index) {
            *flag = true;
        }
    }
    let dropped = super::clip_boundaries::drop_clipped_away_runs(
        &mut items,
        &mut item_clips,
        &mut replaced_text,
        &mut item_coverage,
    );
    if dropped > 0 {
        log::debug!("page {page_num}: {dropped} text run(s) painted outside their clip left out");
    }

    // Detect dominant text rotation and transform coordinates if needed.
    // Some PDFs embed landscape content in portrait pages using a rotated text
    // matrix (e.g. [0, b, -b, 0, tx, ty] for 90° CCW).  The layout engine
    // assumes x=horizontal, y=vertical — so we swap coordinates to match.
    let (mut items, rects, lines, page_rotation) =
        correct_rotated_page(items, rects, lines, &rotation_votes);
    if page_rotation != PageRotation::Upright {
        rotate_underline_graphics(&mut underline_rects, &mut underline_lines, page_rotation);
    }
    super::underline::mark_underlined_items(
        &mut items,
        &underline_rects,
        &underline_lines,
        page_num,
    );

    if options.bold_from_weight {
        read_bold_from_weight(&mut items, options.bold_weight_threshold);
    }
    // The runs' coverage with the geometry the caller's page box test sees,
    // taken before the merges below join runs into lines.
    debug_assert_eq!(items.len(), item_coverage.len());
    let run_coverage: Vec<RunCoverage> = if options.cmap_coverage {
        items
            .iter()
            .zip(item_coverage.iter())
            .flat_map(|(item, coverage)| {
                coverage.iter().map(move |(font, stats)| RunCoverage {
                    position: Some((item.x, item.y, item.width)),
                    font: font.clone(),
                    stats: *stats,
                })
            })
            .chain(
                unplaced_coverage
                    .into_iter()
                    .map(|(font, stats)| RunCoverage {
                        position: None,
                        font,
                        stats,
                    }),
            )
            .collect()
    } else {
        Vec::new()
    };
    if options.paint_order {
        return Ok((
            (items, rects, lines),
            has_gid_fonts,
            page_rotation,
            skipped_invisible,
            run_coverage,
        ));
    }
    let items = if page_rotation == PageRotation::Upright {
        super::merge_text_items_with_clips(items, &item_clips, visual_rtl, &replaced_text)
    } else {
        // Clips use the original page frame; rotated-page correction is an
        // intentionally unsupported provenance case.
        super::merge_text_items_with_clips(items, &[], visual_rtl, &replaced_text)
    };
    let items = super::merge_subscript_items(items);
    Ok((
        (items, rects, lines),
        has_gid_fonts,
        page_rotation,
        skipped_invisible,
        run_coverage,
    ))
}

/// Counts of text-producing show operators by baseline direction: the
/// page-rotation vote. Operators, not items — one TJ array can split into
/// several items — and never whitespace-only runs or image placeholders.
#[derive(Default)]
struct RotationVotes {
    horizontal: u32,
    /// Runs reading bottom-to-top (baseline turned 90° counter-clockwise).
    ccw: u32,
    /// Runs reading top-to-bottom (baseline turned 90° clockwise).
    cw: u32,
}

impl RotationVotes {
    /// Vote with the device-space direction `(a, b)` of a run's baseline.
    /// Only near-cardinal runs vote: within ~20° of the x axis they are
    /// horizontal, within ~20° of the y axis they split by which way they
    /// run. Diagonal runs (curved titles, watermarks, callouts) abstain, so
    /// a page of them is never turned by a quarter it does not read in.
    fn cast(&mut self, a: f32, b: f32) {
        const TAN_20_DEG: f32 = 0.364;
        let (ax, bx) = (a.abs(), b.abs());
        if bx <= ax * TAN_20_DEG {
            self.horizontal += 1;
        } else if ax <= bx * TAN_20_DEG {
            if b > 0.0 {
                self.ccw += 1;
            } else {
                self.cw += 1;
            }
        }
    }

    /// Vote with a run's reading direction (see `geometry::reading_direction`).
    fn cast_direction(&mut self, (a, b): (f32, f32)) {
        self.cast(a, b);
    }

    /// Vote with a finished item's baseline angle (Form XObject runs arrive
    /// as items, their matrices already consumed).
    fn cast_rotation(&mut self, rotation: f32) {
        let (b, a) = rotation.to_radians().sin_cos();
        self.cast(a, b);
    }
}

/// Detect if most text runs on a page are rotated 90° or 270°, and if so,
/// turn the coordinate frame so they read along +x — the layout engine
/// assumes x is the reading direction and y stacks the lines.
fn correct_rotated_page(
    mut items: Vec<TextItem>,
    mut rects: Vec<PdfRect>,
    mut lines: Vec<PdfLine>,
    votes: &RotationVotes,
) -> (Vec<TextItem>, Vec<PdfRect>, Vec<PdfLine>, PageRotation) {
    // Use the direction votes collected during extraction: for normal text
    // combined[0] (the x-component of the text x-axis) dominates, for 90°
    // rotated text combined[1] does. Votes count text-producing show
    // operators, never items or placeholders: a single rotated run is a
    // stamp or a caption, not a landscape layout, even when a TJ array
    // splits it into several items or an image sits next to it.
    let rotated = votes.ccw + votes.cw;
    let total_votes = votes.horizontal + rotated;
    if total_votes < 2 || rotated * 3 < total_votes * 2 {
        // Less than ~67% of text operators are rotated → not a rotated page
        return (items, rects, lines, PageRotation::Upright);
    }

    // Turn the frame against the dominant direction so those runs read along
    // +x and report `rotation == 0`: counter-clockwise pages (Tm = [0 b -b 0])
    // map (x, y) → (y, -x), clockwise pages ([0 -b b 0]) map (x, y) → (-y, x).
    // The layout engine sorts by y descending, and either mapping sends the
    // visual top of the page (low device x on a CCW page, high device x on a
    // CW page) to high y. A tie between the two directions turns nothing:
    // either choice would mirror half the page.
    let rotation = match votes.cw.cmp(&votes.ccw) {
        std::cmp::Ordering::Greater => PageRotation::Cw,
        std::cmp::Ordering::Less => PageRotation::Ccw,
        std::cmp::Ordering::Equal => return (items, rects, lines, PageRotation::Upright),
    };
    log::debug!(
        "detected rotated page text: {}/{} text ops are rotated ({:?}) — turning coordinates",
        rotated,
        total_votes,
        rotation
    );

    for item in &mut items {
        // Turn the axis-aligned box exactly like the rects below. Items carry
        // their true rotated-run box (see `run_geometry`), so a dominant run
        // lands with x at its start, y on its baseline, and the real advance
        // as `width` — no character-count estimate needed. The same turn puts
        // an upright stray (page number, stamp) where it renders in the
        // corrected frame: as a vertical run.
        rotation.rotate_box(&mut item.x, &mut item.y, &mut item.width, &mut item.height);
        // Only text runs have a baseline; image placeholders keep the `0`
        // they were extracted with.
        if matches!(item.item_type, ItemType::Text) {
            item.rotation = normalize_degrees(item.rotation + rotation.baseline_rebase_degrees());
        }
    }

    for rect in &mut rects {
        rotation.rotate_box(&mut rect.x, &mut rect.y, &mut rect.width, &mut rect.height);
    }

    for line in &mut lines {
        let (x1, y1) = rotation.rotate_point(line.x1, line.y1);
        let (x2, y2) = rotation.rotate_point(line.x2, line.y2);
        line.x1 = x1;
        line.y1 = y1;
        line.x2 = x2;
        line.y2 = y2;
    }

    (items, rects, lines, rotation)
}

fn rotate_underline_graphics(
    rects: &mut [PdfRect],
    lines: &mut [UnderlineLine],
    rotation: PageRotation,
) {
    for rect in rects {
        rotation.rotate_box(&mut rect.x, &mut rect.y, &mut rect.width, &mut rect.height);
    }

    for line in lines {
        let (x1, y1) = rotation.rotate_point(line.x1, line.y1);
        let (x2, y2) = rotation.rotate_point(line.x2, line.y2);
        line.x1 = x1;
        line.y1 = y1;
        line.x2 = x2;
        line.y2 = y2;
    }
}

/// Remove near-duplicate rects (same coordinates within 0.5 pt tolerance).
/// Some PDFs emit a full-page clip path for every text block, producing
/// thousands of identical rects. After dedup these collapse to one rect,
/// which is too few for table detection and gets naturally skipped.
fn dedup_rects(rects: &mut Vec<PdfRect>) {
    if rects.len() <= 1 {
        return;
    }
    // Round to 0.5-pt grid for tolerance, then sort and dedup.
    rects.sort_by(|a, b| {
        let ak = (
            a.page,
            (a.x * 2.0) as i32,
            (a.y * 2.0) as i32,
            (a.width * 2.0) as i32,
            (a.height * 2.0) as i32,
        );
        let bk = (
            b.page,
            (b.x * 2.0) as i32,
            (b.y * 2.0) as i32,
            (b.width * 2.0) as i32,
            (b.height * 2.0) as i32,
        );
        ak.cmp(&bk)
    });
    rects.dedup_by(|a, b| {
        a.page == b.page
            && ((a.x - b.x).abs() < 0.5)
            && ((a.y - b.y).abs() < 0.5)
            && ((a.width - b.width).abs() < 0.5)
            && ((a.height - b.height).abs() < 0.5)
    });
}

#[cfg(test)]
mod tests {

    use super::*;

    fn rect(x: f32, y: f32, w: f32, h: f32, page: u32) -> PdfRect {
        PdfRect {
            x,
            y,
            width: w,
            height: h,
            page,
        }
    }

    #[test]
    fn test_dedup_rects_identical() {
        let mut rects = vec![rect(0.0, 0.0, 612.0, 792.0, 1); 3759];
        dedup_rects(&mut rects);
        assert_eq!(rects.len(), 1);
    }

    #[test]
    fn test_dedup_rects_within_tolerance() {
        let mut rects = vec![
            rect(10.0, 20.0, 100.0, 50.0, 1),
            rect(10.2, 20.1, 100.3, 50.4, 1),
        ];
        dedup_rects(&mut rects);
        assert_eq!(rects.len(), 1);
    }

    #[test]
    fn test_dedup_rects_distinct_kept() {
        let mut rects = vec![
            rect(10.0, 20.0, 100.0, 50.0, 1),
            rect(120.0, 20.0, 100.0, 50.0, 1),
            rect(10.0, 80.0, 100.0, 50.0, 1),
        ];
        dedup_rects(&mut rects);
        assert_eq!(rects.len(), 3);
    }

    #[test]
    fn test_dedup_rects_different_pages_kept() {
        let mut rects = vec![
            rect(0.0, 0.0, 612.0, 792.0, 1),
            rect(0.0, 0.0, 612.0, 792.0, 2),
        ];
        dedup_rects(&mut rects);
        assert_eq!(rects.len(), 2);
    }

    #[test]
    fn test_dedup_rects_empty_and_single() {
        let mut empty: Vec<PdfRect> = vec![];
        dedup_rects(&mut empty);
        assert!(empty.is_empty());

        let mut single = vec![rect(1.0, 2.0, 3.0, 4.0, 1)];
        dedup_rects(&mut single);
        assert_eq!(single.len(), 1);
    }

    // שלום

    #[test]
    fn test_strip_pdf_comments() {
        // Basic comment stripping
        let input = b"BT\n% comment\nTj\nET\n";
        let output = strip_pdf_comments(input);
        assert_eq!(output, b"BT\n \nTj\nET\n");

        // No comments = unchanged
        let input = b"BT\nTj\nET\n";
        let output = strip_pdf_comments(input);
        assert_eq!(output, input.to_vec());

        // Don't strip inside string literals
        let input = b"(text with % not a comment)\n% real comment\n";
        let output = strip_pdf_comments(input);
        assert_eq!(output, b"(text with % not a comment)\n \n");

        // Don't strip inside hex strings
        let input = b"<0033% not a comment>\n% real comment\n";
        let output = strip_pdf_comments(input);
        assert_eq!(output, b"<0033% not a comment>\n \n");

        // PD4ML style: comment between Tj and ET
        let input = b"<0033> Tj\n\t% Mission Statement\n\tET\n";
        let output = strip_pdf_comments(input);
        let output_str = String::from_utf8_lossy(&output);
        assert!(
            output_str.contains("ET"),
            "ET should be preserved after comment stripping"
        );
    }

    #[test]
    fn test_strip_pdf_comments_escaped_parens() {
        // An escaped `\)` must not close the string: the `%` after it is
        // still string content, not a comment (subset fonts routinely map
        // glyphs to `%` and to escaped parens in the same TJ array).
        let input = b"[ (a\\)b) 1 (%) 1 (c) ] TJ\n";
        let output = strip_pdf_comments(input);
        assert_eq!(output, input.to_vec());

        // Same for an escaped `\(` — must not open a phantom string that
        // shields a real comment.
        let input = b"(x\\(y) Tj % real comment\nET\n";
        let output = strip_pdf_comments(input);
        assert_eq!(output, b"(x\\(y) Tj  \nET\n");

        // Escaped backslash before a real close-paren: `\\` ends the escape,
        // the `)` does close the string, and the comment is stripped.
        let input = b"(x\\\\) Tj % comment\nET\n";
        let output = strip_pdf_comments(input);
        assert_eq!(output, b"(x\\\\) Tj  \nET\n");
    }

    // ── Rotated-run geometry ─────────────────────────────────────────────

    #[test]
    fn image_placeholders_keep_zero_rotation_on_rotated_pages() {
        let text = |x: f32, y: f32| TextItem {
            baseline_shift: 0.0,
            text: "run".to_string(),
            x,
            y,
            width: 12.0,
            height: 36.0,
            rotation: 90.0,
            advance_known: true,
            font: "Helvetica".to_string(),
            font_tag: "F1".to_string(),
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
            is_strikeout: false,
            layout_strikeout: false,
            item_type: ItemType::Text,
            mcid: None,
        };
        let mut image = text(50.0, 50.0);
        image.text = "[Image: Im0]".to_string();
        image.item_type = ItemType::Image;
        image.rotation = 0.0;
        image.width = 100.0;
        image.height = 40.0;
        let votes = RotationVotes {
            horizontal: 0,
            ccw: 3,
            cw: 0,
        };
        let (items, _, _, rotation) = correct_rotated_page(
            vec![
                text(188.0, 100.0),
                text(228.0, 100.0),
                text(268.0, 100.0),
                image,
            ],
            Vec::new(),
            Vec::new(),
            &votes,
        );
        assert_eq!(rotation, PageRotation::Ccw);
        let image = items.iter().find(|i| i.text.starts_with("[Image")).unwrap();
        assert_eq!(image.rotation, 0.0);
        // The box still turns with the page: x = old y, y = -(old right edge).
        assert_eq!(
            (image.x, image.y, image.width, image.height),
            (50.0, -150.0, 40.0, 100.0)
        );
        assert!(items
            .iter()
            .filter(|i| i.text == "run")
            .all(|i| i.rotation == 0.0));
    }

    #[test]
    fn single_rotated_run_next_to_an_image_does_not_turn_the_page() {
        let run = TextItem {
            baseline_shift: 0.0,
            text: "stamp".to_string(),
            x: 188.0,
            y: 100.0,
            width: 12.0,
            height: 36.0,
            rotation: 90.0,
            advance_known: true,
            font: "Helvetica".to_string(),
            font_tag: "F1".to_string(),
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
            is_strikeout: false,
            layout_strikeout: false,
            item_type: ItemType::Text,
            mcid: None,
        };
        let mut image = run.clone();
        image.text = "[Image: Im0]".to_string();
        image.item_type = ItemType::Image;
        image.rotation = 0.0;
        let votes = RotationVotes {
            horizontal: 0,
            ccw: 1,
            cw: 0,
        };
        let (items, _, _, rotation) =
            correct_rotated_page(vec![run.clone(), image], Vec::new(), Vec::new(), &votes);
        assert_eq!(rotation, PageRotation::Upright);
        let kept = items.iter().find(|i| i.text == "stamp").unwrap();
        assert_eq!((kept.x, kept.y, kept.rotation), (run.x, run.y, 90.0));
    }
}
