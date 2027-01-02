//! Core line-to-markdown conversion loop with table/image interleaving.

use crate::fast::{HashMap, HashSet};

use crate::types::TextLine;

use super::analysis::{
    bold_heading_level, calculate_font_stats, compute_heading_tiers, compute_paragraph_threshold,
    detect_header_level, font_size_rarity, has_dot_leaders, is_heading_fragment,
    is_leader_continuation, is_toc_entry_line, is_toc_marker_heading, trailing_leader_dots,
};
use super::classify::{format_list_item, is_caption_line, is_list_item, starts_with_bullet_marker};
use super::heading::classify_heading_sequences;
use super::postprocess::clean_markdown;
use super::preprocess::{merge_drop_caps, merge_heading_lines};
use super::MarkdownOptions;

/// Markdown block with its physical position. Tables and images share this representation because both are
/// removed before text-line grouping and reinserted during conversion.
#[derive(Debug, Clone)]
pub(super) struct PositionedMarkdown {
    y: f32,
    markdown: String,
}

impl PositionedMarkdown {
    pub(super) fn new(y: f32, markdown: String) -> Self {
        Self { y, markdown }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum PositionedBlockKind {
    Table,
    Image,
}

type PositionedBlockRef<'a> = (PositionedBlockKind, usize, &'a PositionedMarkdown);

fn positioned_blocks_for_page<'a>(
    page: u32,
    page_tables: &'a HashMap<u32, Vec<PositionedMarkdown>>,
    page_images: &'a HashMap<u32, Vec<PositionedMarkdown>>,
) -> Vec<PositionedBlockRef<'a>> {
    // Tables in detection order, then images in input order.
    let mut blocks = Vec::new();
    if let Some(tables) = page_tables.get(&page) {
        blocks.extend(
            tables
                .iter()
                .enumerate()
                .map(|(idx, table)| (PositionedBlockKind::Table, idx, table)),
        );
    }
    if let Some(images) = page_images.get(&page) {
        blocks.extend(
            images
                .iter()
                .enumerate()
                .map(|(idx, image)| (PositionedBlockKind::Image, idx, image)),
        );
    }
    blocks
}

/// Pre-scan lines to find "isolated" ones: short lines with paragraph breaks both
/// before and after.  These are heading candidates even at body font size — common
/// in academic papers ("Acknowledgements", "B.3 Prompt Engineering").
fn find_isolated_lines(lines: &[TextLine], base_size: f32, para_threshold: f32) -> HashSet<usize> {
    let mut set = HashSet::default();
    for i in 0..lines.len() {
        let line = &lines[i];
        let plain = line.text();
        let trimmed = plain.trim();
        let word_count = trimmed.split_whitespace().count();
        if !(1..=6).contains(&word_count) || trimmed.len() <= 3 {
            continue;
        }
        let font_size = line.items.first().map(|it| it.font_size).unwrap_or(0.0);
        if font_size < base_size * 0.95 {
            continue;
        }
        if is_list_item(trimmed) || is_caption_line(trimmed) {
            continue;
        }

        // Reject lines that look like wrapped paragraph text:
        // ends with hyphen, comma, preposition, or lowercase continuation
        let last_char = trimmed.chars().last().unwrap_or(' ');
        if last_char == '-' || last_char == ',' || last_char == ';' {
            continue;
        }
        // Last word is a common continuation word → wrapped paragraph
        let last_word = trimmed.split_whitespace().last().unwrap_or("");
        let continuation_words = [
            "the", "a", "an", "and", "or", "of", "in", "to", "for", "with", "by", "on", "at",
            "from", "as", "is", "are", "was", "were", "be", "that", "this", "their", "its", "our",
            "your", "has", "have", "had", "not",
        ];
        if continuation_words.contains(&last_word.to_lowercase().as_str()) {
            continue;
        }

        // Paragraph break BEFORE
        let break_before = if i == 0 {
            true
        } else {
            let prev = &lines[i - 1];
            prev.page != line.page || (prev.y - line.y).abs() > para_threshold
        };

        // Paragraph break AFTER
        let break_after = if i + 1 >= lines.len() {
            true
        } else {
            let next = &lines[i + 1];
            next.page != line.page || (line.y - next.y).abs() > para_threshold
        };

        if !break_before || !break_after {
            continue;
        }

        set.insert(i);
    }

    // Density guard: if too many lines on a page are "isolated", they're
    // all paragraph lines in a multi-column layout, not headings.  Real
    // headings are rare — at most ~20% of lines on a page.
    let mut page_line_counts: HashMap<u32, (usize, usize)> = HashMap::default(); // (total, isolated)
    for (i, line) in lines.iter().enumerate() {
        let entry = page_line_counts.entry(line.page).or_insert((0, 0));
        entry.0 += 1;
        if set.contains(&i) {
            entry.1 += 1;
        }
    }
    for (&page, &(total, isolated)) in &page_line_counts {
        // The ratio only means something on pages dense enough for a
        // multi-column misfire; on sparse pages (covers, ToC pages with a
        // lone title) one isolated line is 25%+ of the page and exactly the
        // line isolation exists to find.
        if total >= 10 && isolated as f32 / total as f32 > 0.25 {
            set.retain(|&i| lines[i].page != page);
        }
    }

    set
}

/// Pre-scan body-size all-bold runs that are too long to be headings.
///
/// Some academic PDFs use an all-bold abstract/summary paragraph immediately
/// after the author block.  A line-local bold heading heuristic sees each
/// wrapped visual line as "standalone" once the first line is misclassified,
/// producing a stack of `##` headings.  Multi-line body-size bold runs with a
/// paragraph-sized word count should stay paragraph text.
/// Merge 2-3 consecutive all-bold body-size lines into one line when the
/// group is isolated (paragraph break before and after) and short enough to
/// be a heading. Longer/wordier bold runs are wrapped bold paragraphs and
/// are left for `find_wrapped_bold_paragraph_lines` to suppress.
/// "9.5. ", "12.3.1. " — section-numbered heading prefix followed by a word.
fn starts_with_section_number(t: &str) -> bool {
    let t = t.trim_start();
    let mut rest = t;
    let mut groups = 0;
    loop {
        let digits = rest.chars().take_while(|c| c.is_ascii_digit()).count();
        if digits == 0 || digits > 3 {
            break;
        }
        groups += 1;
        rest = &rest[digits..];
        if let Some(r) = rest.strip_prefix('.') {
            rest = r;
        } else {
            break;
        }
    }
    // Two components minimum ("9.5. "): a single "1. " is an ordered list
    // item, and this prefix bypasses the isolation checks entirely.
    groups >= 2
        && rest.starts_with(char::is_whitespace)
        && rest.trim_start().starts_with(|c: char| c.is_alphabetic())
}

fn merge_wrapped_bold_heading_groups(
    lines: Vec<TextLine>,
    base_size: f32,
    para_threshold: f32,
) -> Vec<TextLine> {
    let mut out: Vec<TextLine> = Vec::with_capacity(lines.len());
    let mut i = 0usize;
    while i < lines.len() {
        if !is_body_size_all_bold_line(&lines[i], base_size) {
            out.push(lines[i].clone());
            i += 1;
            continue;
        }
        let start = i;
        let mut end = i;
        let mut word_count = lines[i].text().split_whitespace().count();
        while end + 1 < lines.len()
            && is_body_size_all_bold_line(&lines[end + 1], base_size)
            && is_wrapped_same_style_line(&lines[end], &lines[end + 1], para_threshold)
        {
            end += 1;
            word_count += lines[end].text().split_whitespace().count();
        }
        let line_count = end - start + 1;
        // Column-local isolation: on interleaved multi-column pages the
        // vector neighbors may be the other column's lines, so judge the
        // break by x-overlapping lines only.
        let gx0 = lines[start..=end]
            .iter()
            .flat_map(|l| l.items.iter().map(|i| i.x))
            .fold(f32::INFINITY, f32::min);
        let gx1 = lines[start..=end]
            .iter()
            .flat_map(|l| l.items.iter().map(|i| i.x + i.width))
            .fold(f32::NEG_INFINITY, f32::max);
        let overlaps_x = |l: &TextLine| {
            let lx0 = l.items.iter().map(|i| i.x).fold(f32::INFINITY, f32::min);
            let lx1 = l
                .items
                .iter()
                .map(|i| i.x + i.width)
                .fold(f32::NEG_INFINITY, f32::max);
            lx0 < gx1 && lx1 > gx0
        };
        let page = lines[start].page;
        let break_before = !lines.iter().any(|l| {
            l.page == page
                && l.y > lines[start].y
                && l.y - lines[start].y <= para_threshold
                && overlaps_x(l)
        });
        let break_after = !lines.iter().any(|l| {
            l.page == page
                && l.y < lines[end].y
                && lines[end].y - l.y <= para_threshold
                && overlaps_x(l)
        });
        let numbered = starts_with_section_number(&lines[start].text());
        if (2..=3).contains(&line_count)
            && word_count <= 15
            && ((break_before && break_after) || numbered)
        {
            let mut merged = lines[start].clone();
            for l in &lines[start + 1..=end] {
                merged.items.extend(l.items.iter().cloned());
            }
            out.push(merged);
        } else {
            for l in &lines[start..=end] {
                out.push(l.clone());
            }
        }
        i = end + 1;
    }
    out
}

fn find_wrapped_bold_paragraph_lines(
    lines: &[TextLine],
    base_size: f32,
    para_threshold: f32,
) -> (HashSet<usize>, HashSet<usize>) {
    let mut set = HashSet::default();
    let mut quoted = HashSet::default();
    let mut i = 0usize;

    while i < lines.len() {
        if !is_body_size_all_bold_line(&lines[i], base_size) {
            i += 1;
            continue;
        }

        let start = i;
        let mut end = i;
        let mut word_count = lines[i].text().split_whitespace().count();

        while end + 1 < lines.len()
            && is_body_size_all_bold_line(&lines[end + 1], base_size)
            && is_wrapped_same_style_line(&lines[end], &lines[end + 1], para_threshold)
        {
            end += 1;
            word_count += lines[end].text().split_whitespace().count();
        }

        let line_count = end - start + 1;
        // A long enclosed quotation is prose even when it wraps to only two
        // lines. Keep its indices separate so only this case also vetoes
        // font-tier promotion; the existing unquoted paragraph policy stays.
        let quoted_prose =
            line_count >= 2 && word_count > 20 && has_enclosing_double_quotes(&lines[start..=end]);
        if (line_count >= 3 && word_count > 20) || quoted_prose {
            for idx in start..=end {
                set.insert(idx);
                if quoted_prose {
                    quoted.insert(idx);
                }
            }
        }

        i = end + 1;
    }

    (set, quoted)
}

fn has_enclosing_double_quotes(lines: &[TextLine]) -> bool {
    let text = lines
        .iter()
        .map(TextLine::text)
        .collect::<Vec<_>>()
        .join(" ");
    let text = text.trim();
    [('“', '”'), ('"', '"')].iter().any(|&(open, close)| {
        text.strip_prefix(open)
            .and_then(|body| body.split_once(close))
            // Two independently quoted titles are not one quoted paragraph.
            .is_some_and(|(body, suffix)| !body.contains(open) && is_quote_suffix(suffix))
    })
}

fn is_quote_suffix(mut suffix: &str) -> bool {
    loop {
        suffix = suffix.trim_start();
        let Some(first) = suffix.chars().next() else {
            return true;
        };
        match first {
            // Accept punctuation and recognizable footnote markers, never
            // arbitrary prose or another quotation after the closing quote.
            '.' | ',' | ';' | ':' | '!' | '?' | '…' | '*' | '†' | '‡' | '⁰' | '¹' | '²' | '³'
            | '⁴' | '⁵' | '⁶' | '⁷' | '⁸' | '⁹' => {
                suffix = &suffix[first.len_utf8()..];
            }
            '[' | '(' => {
                let close = if first == '[' { ']' } else { ')' };
                let Some((reference, rest)) = suffix[1..].split_once(close) else {
                    return false;
                };
                if !is_numeric_quote_reference(reference, first == '[') {
                    return false;
                }
                suffix = rest;
            }
            _ => return false,
        }
    }
}

fn is_numeric_quote_reference(mut reference: &str, allow_list: bool) -> bool {
    loop {
        reference = reference.trim_start();
        let digits = reference.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return false;
        }
        reference = reference[digits..].trim_start();
        if reference.is_empty() {
            return true;
        }
        let separator = reference.chars().next().unwrap();
        if !allow_list || !matches!(separator, ',' | '-' | '–') {
            return false;
        }
        reference = &reference[separator.len_utf8()..];
    }
}

fn is_body_size_all_bold_line(line: &TextLine, base_size: f32) -> bool {
    let Some(first) = line.items.first() else {
        return false;
    };
    first.font_size >= base_size * 0.95
        && first.font_size < base_size * 1.2
        && line
            .items
            .iter()
            .all(|item| item.is_bold && (item.font_size - first.font_size).abs() < 0.5)
}

fn is_wrapped_same_style_line(prev: &TextLine, next: &TextLine, para_threshold: f32) -> bool {
    if prev.page != next.page {
        return false;
    }

    let y_gap = prev.y - next.y;
    if !(y_gap > 0.0 && y_gap <= para_threshold) {
        return false;
    }

    let prev_x = prev.items.first().map(|item| item.x).unwrap_or(0.0);
    let next_x = next.items.first().map(|item| item.x).unwrap_or(0.0);
    (prev_x - next_x).abs() <= 40.0
}

/// Merge continuation tables that span across page breaks.
///
/// When consecutive pages each have exactly one table with the same number of columns
/// AND both pages are table-only (no non-table text), treat them as a single table.
/// We strip their header+separator rows and append their data rows to the first page's
/// table, then remove them from later pages.
pub(super) fn merge_continuation_tables(
    page_tables: &mut crate::fast::HashMap<u32, Vec<PositionedMarkdown>>,
    table_only_pages: &HashSet<u32>,
) {
    let mut sorted_pages: Vec<u32> = page_tables.keys().copied().collect();
    sorted_pages.sort();

    if sorted_pages.len() < 2 {
        return;
    }

    // Find runs of consecutive pages that each have exactly one table with matching columns
    let mut i = 0;
    while i < sorted_pages.len() {
        let first_page = sorted_pages[i];
        let first_tables = match page_tables.get(&first_page) {
            Some(t) if t.len() == 1 => t,
            _ => {
                i += 1;
                continue;
            }
        };

        // First page must be table-only to start a merge chain
        if !table_only_pages.contains(&first_page) {
            i += 1;
            continue;
        }

        let first_col_count = count_table_columns(&first_tables[0].markdown);
        if first_col_count == 0 {
            i += 1;
            continue;
        }

        // Collect continuation pages (must also be table-only)
        let mut continuation_pages = Vec::new();
        let mut j = i + 1;
        while j < sorted_pages.len() {
            let next_page = sorted_pages[j];
            // Must be consecutive page numbers
            let prev_page = if continuation_pages.is_empty() {
                first_page
            } else {
                *continuation_pages.last().unwrap()
            };
            if next_page != prev_page + 1 {
                break;
            }

            // Continuation page must be table-only
            if !table_only_pages.contains(&next_page) {
                break;
            }

            let next_tables = match page_tables.get(&next_page) {
                Some(t) if t.len() == 1 => t,
                _ => break,
            };

            let next_col_count = count_table_columns(&next_tables[0].markdown);
            if next_col_count != first_col_count {
                break;
            }

            continuation_pages.push(next_page);
            j += 1;
        }

        if !continuation_pages.is_empty() {
            // Collect data rows from continuation pages
            let mut extra_rows = String::new();
            for &cont_page in &continuation_pages {
                if let Some(tables) = page_tables.get(&cont_page) {
                    let table_md = &tables[0].markdown;
                    // Skip header row (line 1) and separator row (line 2), keep the rest
                    for (line_idx, line) in table_md.lines().enumerate() {
                        if line_idx >= 2 {
                            extra_rows.push_str(line);
                            extra_rows.push('\n');
                        }
                    }
                }
            }

            // Append continuation rows to the first page's table
            if let Some(tables) = page_tables.get_mut(&first_page) {
                tables[0].markdown.push_str(&extra_rows);
            }

            // Remove continuation pages from the map
            for &cont_page in &continuation_pages {
                page_tables.remove(&cont_page);
            }

            // Skip past the merged pages
            i = j;
        } else {
            i += 1;
        }
    }
}

/// Count the number of columns in a markdown table by counting `|` in the separator row.
fn count_table_columns(table_md: &str) -> usize {
    // The separator row is the second line, containing "| --- | --- |"
    if let Some(sep_line) = table_md.lines().nth(1) {
        if sep_line.contains("---") {
            // Count cells: number of | minus 1 (leading |), but handle edge cases
            let pipes = sep_line.chars().filter(|&c| c == '|').count();
            return if pipes >= 2 { pipes - 1 } else { 0 };
        }
    }
    0
}

/// Flush any remaining tables and images for a given page
fn flush_page_tables_and_images(
    page: u32,
    page_blocks: &HashMap<u32, Vec<PositionedBlockRef<'_>>>,
    inserted_tables: &mut HashSet<(u32, usize)>,
    inserted_images: &mut HashSet<(u32, usize)>,
    output: &mut String,
    in_paragraph: &mut bool,
) {
    let Some(blocks) = page_blocks.get(&page) else {
        return;
    };
    for &(kind, idx, block) in blocks {
        let already_inserted = match kind {
            PositionedBlockKind::Table => inserted_tables.contains(&(page, idx)),
            PositionedBlockKind::Image => inserted_images.contains(&(page, idx)),
        };
        if already_inserted {
            continue;
        }
        if *in_paragraph {
            output.push_str("\n\n");
            *in_paragraph = false;
        }
        output.push('\n');
        output.push_str(&block.markdown);
        output.push('\n');
        match kind {
            PositionedBlockKind::Table => {
                inserted_tables.insert((page, idx));
            }
            PositionedBlockKind::Image => {
                inserted_images.insert((page, idx));
            }
        }
    }
}

/// Convert text lines to markdown, inserting tables and images at appropriate Y positions
pub(super) fn to_markdown_from_lines_with_tables_and_images(
    lines: Vec<TextLine>,
    options: MarkdownOptions,
    page_tables: crate::fast::HashMap<u32, Vec<PositionedMarkdown>>,
    page_images: crate::fast::HashMap<u32, Vec<PositionedMarkdown>>,
    band_split_pages: &HashSet<u32>,
) -> String {
    if lines.is_empty() && page_tables.is_empty() && page_images.is_empty() {
        return String::new();
    }

    // Calculate font statistics
    let font_stats = calculate_font_stats(&lines);
    let base_size = options
        .base_font_size
        .unwrap_or(font_stats.most_common_size);
    let base_size = super::analysis::correct_base_size(&lines, base_size);

    // Merge drop caps with following text
    let lines = merge_drop_caps(lines, base_size);

    // Discover heading tiers for this document
    let heading_tiers = compute_heading_tiers(&lines, base_size);

    // Merge consecutive heading lines at the same level (e.g., wrapped titles)
    let lines = merge_heading_lines(lines, base_size, &heading_tiers);

    // Compute the typical line spacing for paragraph break detection.
    // For double-spaced documents (like legal/government PDFs), the normal
    // line spacing can be 2.3x base_size, which would exceed a fixed 1.8x
    // threshold and cause every line to be treated as a paragraph break.
    let para_threshold = compute_paragraph_threshold(&lines, base_size);

    // Merge wrapped bold headings: a 2-3 line group of consecutive all-bold
    // body-size lines that is isolated as a group (paragraph break before
    // and after) is one heading that wrapped. Left split, the internal line
    // gap breaks each line's isolation and neither classifies as a heading —
    // the whole group then merges into the following body paragraph.
    let lines = merge_wrapped_bold_heading_groups(lines, base_size, para_threshold);

    // Pre-scan: identify isolated lines (paragraph break before AND after).
    // These are heading candidates even without bold/large font — common in
    // academic papers where section titles like "Acknowledgements" sit alone
    // between paragraphs at body font size. Inspired by opendataloader's
    // lookahead in HeadingProcessor (prevNode/nextNode context).
    let isolated_lines = find_isolated_lines(&lines, base_size, para_threshold);
    let (wrapped_bold_paragraph_lines, wrapped_quoted_paragraph_lines) =
        find_wrapped_bold_paragraph_lines(&lines, base_size, para_threshold);

    let sequence_heading_levels = classify_heading_sequences(
        &lines,
        base_size,
        &heading_tiers,
        &isolated_lines,
        &wrapped_bold_paragraph_lines,
    );

    let mut output = String::new();
    let mut current_page = 0u32;
    let mut prev_y = f32::MAX;
    let mut prev_x = 0.0f32;
    let mut in_list = false;
    let mut in_paragraph = false;
    let mut last_list_x: Option<f32> = None;
    // Code lines accumulate here and the fence is emitted only when the
    // block flushes with content — an empty ``` ``` pair can never appear.
    fn flush_code_block(output: &mut String, pending_code: &mut String) {
        let trimmed = pending_code.trim();
        // A fragment too short to be code — a lone ® or stray glyph set in
        // a mono face — reads better as plain text than as a fenced block.
        if trimmed.chars().count() < 3 {
            if !trimmed.is_empty() {
                output.push_str(trimmed);
                output.push_str("\n\n");
            }
        } else {
            output.push_str("```\n");
            output.push_str(pending_code);
            output.push_str("```\n");
        }
        pending_code.clear();
    }

    let mut in_code_block = false;
    let mut pending_code = String::new();
    let mut prev_had_dot_leaders = false;
    let mut paragraph_in_wrapped_bold_run = false;
    let mut toc_suppress_page: Option<u32> = None;
    let mut inserted_tables: HashSet<(u32, usize)> = HashSet::default();
    let mut inserted_images: HashSet<(u32, usize)> = HashSet::default();

    // Collect all pages that have tables or images (including image-only pages)
    let mut all_content_pages: Vec<u32> = page_tables
        .keys()
        .chain(page_images.keys())
        .copied()
        .collect();
    all_content_pages.sort();
    all_content_pages.dedup();
    // Build the unified table/image order once per page. This is only a
    // meaningful sort on chart/prose pages; ordinary pages retain their
    // legacy table-then-image order without repeating work for every line.
    let page_blocks: HashMap<u32, Vec<PositionedBlockRef<'_>>> = all_content_pages
        .iter()
        .map(|&page| {
            (
                page,
                positioned_blocks_for_page(page, &page_tables, &page_images),
            )
        })
        .collect();

    for (line_idx, line) in lines.iter().enumerate() {
        // Page break
        if line.page != current_page {
            // Flush current page's remaining tables and images
            if current_page > 0 {
                if in_code_block {
                    flush_code_block(&mut output, &mut pending_code);
                    in_code_block = false;
                }
                flush_page_tables_and_images(
                    current_page,
                    &page_blocks,
                    &mut inserted_tables,
                    &mut inserted_images,
                    &mut output,
                    &mut in_paragraph,
                );
                if in_paragraph {
                    output.push_str("\n\n");
                    in_paragraph = false;
                }
                output.push_str("\n\n");
            }

            // Flush any intermediate pages (image-only or table-only) between
            // current_page and line.page that have no text lines
            for &p in &all_content_pages {
                if p <= current_page {
                    continue;
                }
                if p >= line.page {
                    break;
                }
                flush_page_tables_and_images(
                    p,
                    &page_blocks,
                    &mut inserted_tables,
                    &mut inserted_images,
                    &mut output,
                    &mut in_paragraph,
                );
                if in_paragraph {
                    output.push_str("\n\n");
                    in_paragraph = false;
                }
                output.push_str("\n\n");
            }

            current_page = line.page;
            prev_y = f32::MAX;
            prev_x = 0.0;
            paragraph_in_wrapped_bold_run = false;

            if options.include_page_numbers {
                output.push_str(&format!("<!-- Page {} -->\n\n", current_page));
            }
        }

        // Insert tables and images through one ordered stream. Chart/prose
        // pages sort by zone, column, and physical Y; ordinary pages retain
        // the legacy table-then-image input order.
        if let Some(blocks) = page_blocks.get(&current_page) {
            for &(kind, idx, block) in blocks {
                let already_inserted = match kind {
                    PositionedBlockKind::Table => inserted_tables.contains(&(current_page, idx)),
                    PositionedBlockKind::Image => inserted_images.contains(&(current_page, idx)),
                };
                if block.y > line.y && !already_inserted {
                    // Code lines buffer until their block closes; flush them
                    // first so this block cannot jump ahead of code that
                    // precedes it in reading order. A code line after the
                    // block reopens a new fence naturally.
                    if in_code_block {
                        flush_code_block(&mut output, &mut pending_code);
                        in_code_block = false;
                    }
                    if in_paragraph {
                        output.push_str("\n\n");
                        in_paragraph = false;
                        paragraph_in_wrapped_bold_run = false;
                    }
                    output.push('\n');
                    output.push_str(&block.markdown);
                    output.push('\n');
                    match kind {
                        PositionedBlockKind::Table => {
                            inserted_tables.insert((current_page, idx));
                        }
                        PositionedBlockKind::Image => {
                            inserted_images.insert((current_page, idx));
                        }
                    }
                }
            }
        }

        // Paragraph break: large forward Y gap (normal) or large backward jump
        // (newspaper columns emitted sequentially on the same page).
        let y_gap = prev_y - line.y;
        let line_x = line.items.first().map(|i| i.x).unwrap_or(0.0);
        let is_para_break = y_gap.abs() > para_threshold;
        // Also break when X jumps significantly at the same Y level on
        // pages with band-split side-by-side layout.  This prevents
        // interleaved left/right band lines from merging into one paragraph.
        let is_band_switch = band_split_pages.contains(&line.page)
            && y_gap.abs() <= para_threshold
            && (prev_x - line_x).abs() > 50.0
            && prev_y < f32::MAX;
        let line_all_bold = !line.items.is_empty() && line.items.iter().all(|item| item.is_bold);
        let line_in_wrapped_bold_run = wrapped_bold_paragraph_lines.contains(&line_idx);
        let is_bold_to_regular_break = in_paragraph
            && paragraph_in_wrapped_bold_run
            && !line_in_wrapped_bold_run
            && !line_all_bold
            && y_gap > base_size * 1.2
            && y_gap <= para_threshold;
        if (is_para_break || is_band_switch || is_bold_to_regular_break) && in_paragraph {
            output.push_str("\n\n");
            in_paragraph = false;
            paragraph_in_wrapped_bold_run = false;
        }
        // Don't immediately end list on paragraph break
        // Let the continuation check below decide if we're still in a list
        let (prior_y, prior_x) = (prev_y, prev_x);
        prev_y = line.y;
        prev_x = line_x;

        // Get text with optional bold/italic formatting
        let text = line.text_with_formatting(
            options.detect_bold,
            options.detect_italic,
            options.detect_underline,
        );
        let trimmed = text.trim();

        // Also get plain text for pattern matching (list detection, captions, etc.)
        let plain_text = line.text();
        let plain_trimmed = plain_text.trim();

        if trimmed.is_empty() {
            continue;
        }

        // Detect figure/table captions and source citations
        // These should be on their own line followed by a paragraph break
        // Determine if this line is code, by its font, for
        // block accumulation. Font-based detection only opens a block at a
        // paragraph boundary: a mono-set line that continues an open prose
        // paragraph is the producer smearing an inline code literal's style
        // across a wrapped line (HTML-to-PDF exports do this), and fencing
        // it would cut the sentence in three.
        let is_code_line = options.detect_code
            && (in_code_block || !in_paragraph)
            && super::classify::line_is_monospace(line);
        if !in_code_block
            && !is_code_line
            && !is_para_break
            && !is_band_switch
            && is_leader_continuation(plain_trimmed)
            && extend_leader(&mut output, plain_trimmed)
        {
            // The tail of a leader painted as its own run has been folded
            // into the leader line before it; nothing else about the state
            // changes, so the next line is treated exactly as if this one
            // had not been painted. Only a vertically adjacent run in the
            // same band counts (a paragraph-sized gap or the other column
            // means the dots belong to nothing), a run with no leader line before it (a table's "rows omitted"
            // ellipsis, a stray leader) keeps its usual handling below, and
            // a monospace run is code. The next line measures its gap and
            // band from the text line, not from the tail.
            prev_y = prior_y;
            prev_x = prior_x;
            continue;
        }

        // Close code block when transitioning to non-code
        if in_code_block && !is_code_line {
            flush_code_block(&mut output, &mut pending_code);
            in_code_block = false;
        }

        if is_caption_line(plain_trimmed) {
            if in_paragraph {
                output.push_str("\n\n");
                in_paragraph = false;
                paragraph_in_wrapped_bold_run = false;
            }
            output.push_str(trimmed);
            output.push_str("\n\n");
            continue;
        }

        // Protect wrapped list items: when inside a list, a visually-continuing
        // line (same indent, line-wrap spacing) must not be reclassified as a
        // heading by the font heuristic — PDFs often bold the lead phrase of a
        // list item across multiple wrap lines, and an all-bold middle line
        // would otherwise split one item into a heading + stray body text.
        // We gate on the document's paragraph threshold so genuine section
        // headings that follow a numbered paragraph (y_gap > para_threshold)
        // remain detectable.
        let looks_like_list_continuation = in_list
            && match (last_list_x, line.items.first().map(|i| i.x)) {
                (Some(list_x), Some(curr_x)) => {
                    let x_ok = curr_x >= list_x - 5.0 && curr_x <= list_x + 50.0;
                    let y_ok = y_gap >= 0.0 && y_gap <= para_threshold;
                    x_ok && y_ok && !is_list_item(plain_trimmed)
                }
                _ => false,
            };

        let heading = if options.detect_headers
            && !wrapped_quoted_paragraph_lines.contains(&line_idx)
            && !is_code_line
            && !looks_like_list_continuation
            && plain_trimmed.len() > 3
            && plain_trimmed.split_whitespace().count() <= 15
            && !starts_with_bullet_marker(plain_trimmed)
            && !is_toc_entry_line(plain_trimmed)
            && !is_heading_fragment(plain_trimmed)
            && toc_suppress_page != Some(line.page)
        {
            let line_font_size = line.items.first().map(|i| i.font_size).unwrap_or(base_size);
            detect_header_level(
                line_font_size,
                base_size,
                &heading_tiers,
                crate::markdown::analysis::line_is_mostly_bold(line),
            )
            .or_else(|| {
                // Rarity-based heading detection (inspired by opendataloader).
                // Heading probability scoring with lookahead context.
                // Score = rarity * 0.5 + bold * 0.3 + standalone * 0.2
                //       + isolated * 0.3 (paragraph break before AND after)
                // Only consider lines at or above body font size.
                if line_font_size < base_size * 0.95 {
                    return None;
                }
                let word_count = plain_trimmed.split_whitespace().count();
                if !(1..=15).contains(&word_count) {
                    return None;
                }
                if wrapped_bold_paragraph_lines.contains(&line_idx) {
                    return None;
                }
                let rarity = font_size_rarity(line_font_size, &font_stats);
                let all_bold = !line.items.is_empty() && line.items.iter().all(|i| i.is_bold);
                let standalone = !in_paragraph;
                let isolated = isolated_lines.contains(&line_idx);

                let score = rarity * 0.5
                    + if all_bold { 0.3 } else { 0.0 }
                    + if standalone { 0.2 } else { 0.0 }
                    + if isolated { 0.3 } else { 0.0 };

                // Require standalone + at least one strong signal.
                // Non-bold, non-isolated lines need very high rarity (≥0.97)
                // to avoid classifying ordinary body text as headings in
                // multi-column layouts where column switches break
                // paragraph continuity and minor font-size variation
                // inflates rarity scores.
                let has_strong_signal = all_bold || isolated || (rarity >= 0.97 && word_count <= 8);
                // Single-word headings ("IMPLEMENTATION", "CONTENTS",
                // "Replace") are common. All-bold single words qualify when
                // standalone (paragraph break before / page top) — headings
                // hug their section's first paragraph, so requiring a break
                // after as well missed most of them. Mixed bold lead-ins
                // ("Note: ...") are excluded by all_bold.
                let enough_words = word_count >= 2 || (all_bold && plain_trimmed.len() >= 4);
                let numbered_bold = all_bold && starts_with_section_number(plain_trimmed);
                if numbered_bold
                    || (score >= 0.5 && standalone && enough_words && has_strong_signal)
                {
                    Some(bold_heading_level(&heading_tiers))
                } else {
                    None
                }
            })
            .or_else(|| sequence_heading_levels.get(&line_idx).copied())
        } else {
            None
        };

        if let Some(level) = heading {
            if in_paragraph {
                output.push_str("\n\n");
                in_paragraph = false;
                paragraph_in_wrapped_bold_run = false;
            }
            let prefix = "#".repeat(level);
            // Plain text for headers (no redundant bold/italic inside `#`),
            // but underline is preserved: `<u>` carries meaning `#` doesn't.
            let heading_text = if options.detect_underline {
                line.text_with_formatting(false, false, true)
            } else {
                plain_text.clone()
            };
            output.push_str(&format!("{} {}\n\n", prefix, heading_text.trim()));
            if is_toc_marker_heading(plain_trimmed) {
                toc_suppress_page = Some(line.page);
            }
            in_list = false;
            continue;
        }

        // Detect list items
        if options.detect_lists && is_list_item(plain_trimmed) {
            if in_paragraph {
                output.push_str("\n\n");
                in_paragraph = false;
                paragraph_in_wrapped_bold_run = false;
            }
            let formatted = format_list_item(trimmed);
            output.push_str(&formatted);
            output.push('\n');
            in_list = true;
            last_list_x = line.items.first().map(|i| i.x);
            continue;
        } else if in_list {
            // Check if this line is a continuation of the previous list item
            // Continuations have similar X position and reasonable Y gap
            let line_x = line.items.first().map(|i| i.x);
            let is_continuation = if let (Some(list_x), Some(curr_x)) = (last_list_x, line_x) {
                // Continuation criteria:
                // 1. X is at or past the list text position
                // 2. Y gap is not too large (max ~5 line heights)
                // 3. Not a new list item
                let x_ok = curr_x >= list_x - 5.0 && curr_x <= list_x + 50.0;
                let y_ok = y_gap < base_size * 7.0;
                x_ok && y_ok && !is_list_item(plain_trimmed) && !has_dot_leaders(plain_trimmed)
            } else {
                false
            };

            if is_continuation {
                // Append to previous list item with a space
                if output.ends_with('\n') {
                    output.pop();
                    output.push(' ');
                }
                output.push_str(trimmed);
                output.push('\n');
                continue;
            } else {
                in_list = false;
                last_list_x = None;
            }
        }

        // Code block accumulation (monospace font)
        if is_code_line {
            if in_paragraph {
                output.push_str("\n\n");
                in_paragraph = false;
                paragraph_in_wrapped_bold_run = false;
            }
            in_code_block = true;
            pending_code.push_str(plain_trimmed);
            pending_code.push('\n');
            continue;
        }

        // Regular text - join lines within same paragraph with space
        let cur_dot_leaders = has_dot_leaders(plain_trimmed);
        if in_paragraph {
            if cur_dot_leaders || prev_had_dot_leaders {
                output.push('\n');
            } else {
                output.push(' ');
            }
        }
        output.push_str(trimmed);
        paragraph_in_wrapped_bold_run = if in_paragraph {
            paragraph_in_wrapped_bold_run || line_in_wrapped_bold_run
        } else {
            line_in_wrapped_bold_run
        };
        in_paragraph = true;
        prev_had_dot_leaders = cur_dot_leaders;
    }

    // Close any trailing code block
    if in_code_block {
        flush_code_block(&mut output, &mut pending_code);
    }

    // Flush current page and any remaining pages with tables/images
    // (handles table-only pages after the last text line, and trailing image-only pages)
    flush_page_tables_and_images(
        current_page,
        &page_blocks,
        &mut inserted_tables,
        &mut inserted_images,
        &mut output,
        &mut in_paragraph,
    );
    for &p in &all_content_pages {
        if p <= current_page {
            continue;
        }
        flush_page_tables_and_images(
            p,
            &page_blocks,
            &mut inserted_tables,
            &mut inserted_images,
            &mut output,
            &mut in_paragraph,
        );
    }

    // Close final paragraph
    if in_paragraph {
        output.push('\n');
    }

    // Clean up and post-process
    clean_markdown(output, &options)
}

/// Convert text lines to markdown
/// Inline markup the converters emit around a line's text.
const MARKUP_TOKENS: [&str; 10] = [
    "**", "*", "<u>", "</u>", "<s>", "</s>", "<sup>", "</sup>", "<sub>", "</sub>",
];

/// A line made only of dots is the tail of the previous line's leader,
/// painted as a separate run. When the line emitted just before it (one
/// newline back: a paragraph or page break means the dots belong to
/// nothing) is text ending in its leader (`Total assets....`, four or more
/// dots; a period or an ellipsis does not count), extend that leader with the
/// dots, inside any closing emphasis or underline markup, and report true.
/// Otherwise nothing is touched: the caller gives the line its usual
/// handling. This looks at the output rather than paragraph state because a
/// list item or heading may have closed the paragraph.
fn extend_leader(output: &mut String, dots: &str) -> bool {
    // Paragraph lines are separated lazily, so the previous line may still
    // lack its newline; more than one newline is a paragraph or page break.
    let body_len = output.trim_end_matches('\n').len();
    if output.len() - body_len > 1 {
        return false;
    }
    let line_start = output[..body_len].rfind('\n').map_or(0, |i| i + 1);
    let last_line = &output[line_start..body_len];
    // Closing markup after the leader: `**`, `*`, `</u>`, `</s>`, `</sup>`,
    // `</sub>`.
    let mut text_end = last_line.len();
    loop {
        let head = &last_line[..text_end];
        let Some(stripped) = ["**", "*", "</u>", "</s>", "</sup>", "</sub>"]
            .iter()
            .find_map(|m| head.strip_suffix(m))
        else {
            break;
        };
        text_end = stripped.len();
    }
    // Judge the leader on the text itself, with any inline markup removed:
    // a run of four or more dots starting at a standalone dot (not a
    // sentence, an ellipsis or `Wait. . . .`) after a label of its own,
    // which may be a number (`12......`) but not more dots (`<u>....</u>`).
    let plain: String = MARKUP_TOKENS
        .iter()
        .fold(last_line[..text_end].to_string(), |acc, m| {
            acc.replace(m, "")
        });
    if trailing_leader_dots(&plain) < 4
        || !has_dot_leaders(&plain)
        || !plain.chars().any(char::is_alphanumeric)
    {
        return false;
    }
    // Match the line's own leader style: a spaced leader (`. . . .`) takes
    // its tail spaced too, so the punctuation-spacing pass collapses the
    // whole run at once instead of leaving a seam (`. . . ....`).
    let tail = plain.trim_end_matches([' ', '.']).len();
    let spaced = plain[tail..].trim().contains(' ');
    let count = dots.chars().filter(|c| *c == '.').count();
    let run = if spaced {
        " .".repeat(count)
    } else {
        ".".repeat(count)
    };
    output.insert_str(line_start + text_end, &run);
    true
}

#[cfg(test)]
mod tests {

    fn to_markdown_from_lines(lines: Vec<TextLine>, options: MarkdownOptions) -> String {
        to_markdown_from_lines_with_tables_and_images(
            lines,
            options,
            HashMap::default(),
            HashMap::default(),
            &HashSet::default(),
        )
    }

    #[test]
    fn section_number_prefix_detection() {
        assert!(starts_with_section_number(
            "9.5. Adapting to the New Normal"
        ));
        assert!(starts_with_section_number("12.3.1. Deep subsection"));
        assert!(starts_with_section_number("2.1 Systems thinking"));
        assert!(!starts_with_section_number("1. First item in a list"));
        assert!(!starts_with_section_number("24% in October 2020."));
        assert!(!starts_with_section_number("2020 was a hard year"));
        assert!(!starts_with_section_number("Introduction"));
    }

    use super::*;
    use crate::fast::HashMap;
    use crate::types::TextItem;

    fn make_item(text: &str, page: u32, mcid: Option<i64>) -> TextItem {
        TextItem {
            text: text.to_string(),
            x: 72.0,
            y: 700.0,
            width: 100.0,
            height: 12.0,
            font: "Helvetica".to_string(),
            font_tag: String::new(),
            legacy_symbol_rewrite: false,
            font_size: 12.0,
            page,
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
            item_type: crate::types::ItemType::Text,
            mcid,
            baseline_shift: 0.0,
        }
    }

    fn make_line(items: Vec<TextItem>) -> TextLine {
        let y = items.first().map(|i| i.y).unwrap_or(0.0);
        let page = items.first().map(|i| i.page).unwrap_or(1);
        TextLine {
            items,
            y,
            page,
            adaptive_threshold: 0.10,
        }
    }

    fn line_at(text: &str, page: u32, y: f32) -> TextLine {
        let mut item = make_item(text, page, None);
        item.y = y;
        make_line(vec![item])
    }

    #[test]
    fn isolated_lines_kept_on_sparse_pages() {
        // A ToC page with a lone title and one entry far below: the density
        // ratio is 50% but the page is too sparse for the multi-column
        // misfire the guard targets — the title must stay isolated.
        let lines = vec![
            line_at("CONTENTS", 1, 700.0),
            line_at("Chapter One 5", 1, 500.0),
        ];
        let isolated = find_isolated_lines(&lines, 12.0, 20.0);
        assert!(
            isolated.contains(&0),
            "sparse-page title must stay isolated"
        );
    }

    #[test]
    fn isolated_lines_wiped_on_dense_pages() {
        // 12 short lines all with paragraph gaps — the multi-column misfire
        // shape. The guard must clear them all.
        let lines: Vec<TextLine> = (0..12)
            .map(|i| line_at("Short column line", 1, 700.0 - i as f32 * 50.0))
            .collect();
        let isolated = find_isolated_lines(&lines, 12.0, 20.0);
        assert!(
            isolated.is_empty(),
            "dense page of isolated lines must be wiped"
        );
    }

    #[test]
    fn test_font_size_makes_a_heading() {
        let mut item = make_item("Big Title", 1, None);
        item.font_size = 24.0;
        item.height = 24.0;

        let lines = vec![
            make_line(vec![item]),
            make_line(vec![{
                let mut body = make_item("Normal body text.", 1, None);
                body.y = 660.0;
                body
            }]),
        ];

        let md = to_markdown_from_lines_with_tables_and_images(
            lines,
            MarkdownOptions::default(),
            HashMap::default(),
            HashMap::default(),
            &crate::fast::HashSet::default(),
        );

        assert!(
            md.contains("# Big Title"),
            "Font heuristic should detect heading: {md}"
        );
    }

    #[test]
    fn test_rarity_heading_requires_strong_signal() {
        // Simulate a two-column academic paper where body text lines become
        // "standalone" due to column switches.  Body text at the same font
        // size as most of the document should NOT be classified as headings
        // just because of moderate rarity + standalone.
        //
        // Regression: previously, lines with rarity ~0.62 and standalone=true
        // scored 0.51 (>=0.5 threshold), producing hundreds of false ## headings.

        // Create many body-text lines at font_size=10.9 (most common)
        let mut lines = Vec::new();
        for i in 0..20 {
            let mut item = make_item("This is ordinary body text in a paragraph.", 1, None);
            item.font_size = 10.9;
            item.y = 700.0 - i as f32 * 14.0;
            lines.push(make_line(vec![item]));
        }
        // A few lines at a slightly different size (simulating column B text)
        for i in 0..10 {
            let mut item = make_item("Another body text line from the second column.", 1, None);
            item.font_size = 11.0; // slightly different → non-zero rarity
            item.y = 700.0 - i as f32 * 14.0;
            item.x = 320.0; // right column
            lines.push(make_line(vec![item]));
        }
        // One genuine bold heading
        let mut heading_item = make_item("3 Philosophical Perspectives", 1, None);
        heading_item.font_size = 10.9;
        heading_item.is_bold = true;
        heading_item.y = 200.0;
        lines.push(make_line(vec![heading_item]));

        let md = to_markdown_from_lines_with_tables_and_images(
            lines,
            MarkdownOptions::default(),
            HashMap::default(),
            HashMap::default(),
            &crate::fast::HashSet::default(),
        );

        // The bold heading should be detected
        assert!(
            md.contains("## 3 Philosophical Perspectives"),
            "Bold heading should be detected: {md}"
        );

        // Body text lines should NOT be headings
        let heading_count = md.lines().filter(|l| l.starts_with("##")).count();
        assert!(
            heading_count <= 2,
            "Expected at most 2 headings but found {heading_count} in:\n{md}"
        );
    }

    #[test]
    fn test_wrapped_bold_abstract_is_not_split_into_headings() {
        // Regression for arXiv 1107.1353: the opening abstract paragraph is
        // entirely bold at body size. The first wrapped lines used to become
        // separate H2 headings, and the following body paragraph was joined to
        // the bold abstract because the paragraph gap is modest.
        let make = |text: &str, y: f32, font_size: f32, bold: bool| {
            let mut item = make_item(text, 1, None);
            item.y = y;
            item.font_size = font_size;
            item.height = font_size;
            item.is_bold = bold;
            item
        };

        let lines = vec![
            make_line(vec![make(
                "Quantum Nature of Light Measured With a Single Detector",
                747.7,
                25.0,
                true,
            )]),
            make_line(vec![make(
                "Gesine A. Steudle1*, Stefan Schietinger1, David Höckel1",
                651.1,
                11.0,
                false,
            )]),
            make_line(vec![make(
                "Zwiller2, and Oliver Benson1",
                638.5,
                11.0,
                false,
            )]),
            make_line(vec![make(
                "The introduction of light quanta by Einstein in 1905 triggered strong efforts to",
                607.5,
                11.0,
                true,
            )]),
            make_line(vec![make(
                "demonstrate the quantum properties of light directly, without involving matter",
                594.8,
                11.0,
                true,
            )]),
            make_line(vec![make(
                "quantization. It however took more than seven decades for the quantum granularity",
                582.2,
                11.0,
                true,
            )]),
            make_line(vec![make(
                "of light to be observed in the fluorescence of single atoms. Single atoms emit",
                569.5,
                11.0,
                true,
            )]),
            make_line(vec![make(
                "photons one at a time, this is typically demonstrated with a Hanbury-Brown-Twiss",
                556.9,
                11.0,
                true,
            )]),
            make_line(vec![make(
                "Our work significantly simplifies a widely used photon-correlation technique.",
                544.2,
                11.0,
                true,
            )]),
            make_line(vec![make(
                "A photon is a single excitation of a mode of the electromagnetic field.",
                528.7,
                11.0,
                false,
            )]),
        ];

        let md = to_markdown_from_lines_with_tables_and_images(
            lines,
            MarkdownOptions::default(),
            HashMap::default(),
            HashMap::default(),
            &crate::fast::HashSet::default(),
        );

        assert!(
            md.contains("# Quantum Nature of Light Measured With a Single Detector"),
            "title should remain a heading: {md}"
        );
        assert!(
            !md.contains("## The introduction")
                && !md.contains("## demonstrate")
                && !md.contains("## quantization"),
            "bold abstract lines should not become headings: {md}"
        );
        assert!(
            md.contains("technique.**\n\nA photon is a single excitation"),
            "body paragraph should be separated from bold abstract: {md}"
        );
    }

    fn quoted_prose_fixture(first: &str, last: &str, size: f32, italic: bool) -> Vec<TextLine> {
        let mut lines: Vec<_> = (0..10)
            .map(|i| {
                line_at(
                    "Regular paragraph text provides the surrounding document context.",
                    1,
                    740.0 - i as f32 * 14.0,
                )
            })
            .collect();
        for (index, text) in [first, last].iter().enumerate() {
            let mut item = make_item(text, 1, Some(index as i64));
            item.y = 540.0 - index as f32 * 14.0;
            item.font_size = size;
            item.is_bold = true;
            item.is_italic = italic;
            lines.push(make_line(vec![item]));
        }
        lines.push(line_at(
            "Ordinary body text follows the quotation.",
            1,
            480.0,
        ));
        lines
    }

    #[test]
    fn quoted_bold_prose_stays_one_formatted_paragraph() {
        let first =
            "Every member keeps a careful record of each decision and its supporting evidence";
        let last = "so that anyone can review the work and understand how the result was reached.";
        for (open, close) in [('“', '”'), ('"', '"')] {
            for size in [12.0, 13.0] {
                for italic in [false, true] {
                    let first = format!("{open}{first}");
                    let last = format!("{last}{close}");
                    let lines = quoted_prose_fixture(&first, &last, size, italic);
                    let options = MarkdownOptions {
                        base_font_size: Some(12.0),
                        ..MarkdownOptions::default()
                    };
                    let md = to_markdown_from_lines_with_tables_and_images(
                        lines,
                        options,
                        HashMap::default(),
                        HashMap::default(),
                        &HashSet::default(),
                    );
                    {
                        let paragraph = md
                            .split("\n\n")
                            .find(|p| p.contains("Every member"))
                            .unwrap();
                        let markers = if italic { "***" } else { "**" };
                        assert!(
                            paragraph.starts_with(&format!("{markers}{open}Every")),
                            "{md}"
                        );
                        assert!(
                            paragraph.ends_with(&format!("reached.{close}{markers}")),
                            "{md}"
                        );
                        assert_eq!(
                            paragraph
                                .replace('*', "")
                                .split_whitespace()
                                .collect::<Vec<_>>()
                                .join(" "),
                            format!("{first} {last}")
                        );
                        assert!(!paragraph.lines().any(|line| line.starts_with('#')), "{md}");
                    }
                }
            }
        }
    }

    #[test]
    fn quoted_prose_suffixes_preserve_text_and_style_in_both_renderers() {
        for (open, close) in [('“', '”'), ('"', '"')] {
            for suffix in [
                ".",
                ",",
                ";",
                ":",
                "!",
                "?",
                "…",
                " [1]",
                " [1, 2]",
                " [1–3]",
                " [1-3, 5]",
                " (1)",
                "¹",
                "¹²",
                "*",
                "†",
                "‡",
                ". [1]†",
                " [1].",
            ] {
                let first = format!(
                    "{open}Every member keeps a careful record of each decision and its supporting evidence"
                );
                let last = format!(
                    "so that anyone can review the work and understand how the result was reached{close}{suffix}"
                );
                let lines = quoted_prose_fixture(&first, &last, 13.0, true);
                let options = MarkdownOptions {
                    base_font_size: Some(12.0),
                    ..MarkdownOptions::default()
                };
                let md = to_markdown_from_lines_with_tables_and_images(
                    lines,
                    options,
                    HashMap::default(),
                    HashMap::default(),
                    &HashSet::default(),
                );
                {
                    let paragraph = md
                        .split("\n\n")
                        .find(|p| p.contains("Every member"))
                        .unwrap();
                    assert!(paragraph.starts_with(&format!("***{open}Every")), "{md}");
                    assert!(paragraph.ends_with(&format!("{close}{suffix}***")), "{md}");
                    assert_eq!(paragraph.replace("***", ""), format!("{first} {last}"));
                    assert!(!paragraph.lines().any(|line| line.starts_with('#')), "{md}");
                }
            }
        }
    }

    #[test]
    fn quoted_prose_suffixes_reject_prose_and_malformed_references() {
        for suffix in [
            " and another statement follows",
            " 2024",
            " (use this carefully)",
            " (Smith, 2024)",
            " [note]",
            " []",
            " [1,]",
            " [1-]",
            " [1,,2]",
            " [1",
            " (1, 2)",
            " (1",
            " [1] followed by prose",
            " “Another title”",
            " \"Another title\"",
        ] {
            assert!(!is_quote_suffix(suffix), "{suffix}");
            let first =
                "“Every member keeps a careful record of each decision and its supporting evidence";
            let last = format!(
                "so that anyone can review the work and understand how the result was reached.”{suffix}"
            );
            let lines = quoted_prose_fixture(first, &last, 13.0, true);
            let (_, quoted) = find_wrapped_bold_paragraph_lines(&lines, 12.0, 20.0);
            assert!(quoted.is_empty(), "{suffix}");
        }
    }

    #[test]
    fn test_wrapped_bold_lead_in_list_item_not_heading() {
        // Regression: numbered-list items whose bold "lead" phrase wraps onto
        // a second line (e.g. definitions in system cards) must not have the
        // wrapped line reclassified as a heading. The middle line is
        // all_bold + standalone (in_paragraph=false while in_list), which
        // previously tripped the rarity heuristic and emitted #### in the
        // middle of the item, splitting the body into stray bullets.
        let make = |text: &str, x: f32, y: f32, bold: bool| {
            let mut item = make_item(text, 1, None);
            item.x = x;
            item.y = y;
            item.is_bold = bold;
            item
        };

        let lines = vec![
            // "1. **bold lead phrase start**"
            make_line(vec![
                make("1. ", 72.0, 700.0, false),
                make(
                    "Chemical and biological weapons threat model 1 (CB-1): Non-novel",
                    90.0,
                    700.0,
                    true,
                ),
            ]),
            // wrapped continuation of the bold lead — all_bold, same indent
            make_line(vec![make(
                "chemical/biological weapons production capabilities: A model has CB-1",
                90.0,
                686.0,
                true,
            )]),
            // body text of the same list item
            make_line(vec![make(
                "capabilities if it has the ability to significantly help individuals.",
                90.0,
                672.0,
                false,
            )]),
        ];

        let md = to_markdown_from_lines_with_tables_and_images(
            lines,
            MarkdownOptions::default(),
            HashMap::default(),
            HashMap::default(),
            &crate::fast::HashSet::default(),
        );

        assert!(
            !md.contains("#### "),
            "wrapped bold lead must not become a heading: {md}"
        );
        assert!(
            md.lines().filter(|l| l.starts_with("- ")).count() == 0,
            "continuation body must not become a stray bullet: {md}"
        );
        assert!(
            md.contains("1. ") && md.contains("A model has CB-1"),
            "numbered list item should remain intact: {md}"
        );
    }

    #[test]
    fn extend_leader_respects_markup_breaks_and_sentences() {
        let mut out = String::from("**Total assets....**\n");
        assert!(extend_leader(&mut out, ". . ."));
        assert_eq!(out, "**Total assets.......**\n");
        // A paragraph line still waiting for its separator.
        let mut out = String::from("Intro\n\nTotal assets....");
        assert!(extend_leader(&mut out, ".."));
        assert_eq!(out, "Intro\n\nTotal assets......");
        // An ellipsis closing a sentence is not a leader.
        let mut out = String::from("And then...\n");
        assert!(!extend_leader(&mut out, "...."));
        assert_eq!(out, "And then...\n");
        // A spaced leader on the previous line is one too, but a period
        // glued to the word followed by spaced dots is punctuation.
        let mut out = String::from("Total assets . . . .\n");
        assert!(extend_leader(&mut out, ". . ."));
        assert_eq!(out, "Total assets . . . . . . .\n");
        let mut out = String::from("Total assets . . . .\n");
        assert!(extend_leader(&mut out, "..."));
        assert_eq!(out, "Total assets . . . . . . .\n");
        let mut out = String::from("Wait. . . .\n");
        assert!(!extend_leader(&mut out, "...."));
        assert_eq!(out, "Wait. . . .\n");
        // A numeric label is a label; an underlined run of dots is not.
        let mut out = String::from("12......\n");
        assert!(extend_leader(&mut out, "...."));
        assert_eq!(out, "12..........\n");
        let mut out = String::from("<u>........</u>\n");
        assert!(!extend_leader(&mut out, "...."));
        assert_eq!(out, "<u>........</u>\n");
        // Script markup is kept around the extended leader too.
        let mut out = String::from("<sup>Note....</sup>\n");
        assert!(extend_leader(&mut out, ".."));
        assert_eq!(out, "<sup>Note......</sup>\n");
        let mut out = String::from("<sub>Note....</sub>");
        assert!(extend_leader(&mut out, ".."));
        assert_eq!(out, "<sub>Note......</sub>");
        let mut out = String::from("<u>Deficiency....</u>\n");
        assert!(extend_leader(&mut out, "...."));
        assert_eq!(out, "<u>Deficiency........</u>\n");
        // A paragraph or page break in between: the dots belong to nothing.
        let mut out = String::from("Total assets....\n\n");
        assert!(!extend_leader(&mut out, "...."));
        assert_eq!(out, "Total assets....\n\n");
        // A sentence's period, a bare number, or dots alone are not leaders.
        for prev in ["Introduction.\n", "............. 19.2\n", "........\n", ""] {
            let mut out = String::from(prev);
            assert!(!extend_leader(&mut out, "...."), "{prev:?}");
            assert_eq!(out, prev);
        }
    }

    #[test]
    fn spaced_leader_tails_fold_in_the_line_style_and_collapse_cleanly() {
        let lines = vec![
            line_at(
                "Balance of secured claims as per list \"B\" . . . . . .",
                1,
                700.0,
            ),
            line_at(". . . .", 1, 688.0),
            line_at("Secured creditors as per list \"B\" . . . . . .", 1, 676.0),
        ];
        let md = to_markdown_from_lines(lines, MarkdownOptions::default());
        assert!(
            md.contains("Balance of secured claims as per list \"B\"..........\n"),
            "{md}"
        );
        assert!(
            !md.contains(". ....") && !md.contains(".. ."),
            "no seam between spaced and solid dots:\n{md}"
        );
        assert!(
            md.contains("Secured creditors as per list \"B\"......"),
            "{md}"
        );
    }

    #[test]
    fn leader_continuation_lines_extend_the_line_before_them() {
        let lines = vec![
            line_at("Total assets........", 1, 700.0),
            line_at("......", 1, 688.0),
            line_at("Deficiency.......", 1, 676.0),
            line_at("9. Real property as per list \"G\".....", 1, 664.0),
            line_at("........", 1, 652.0),
            line_at("10. Furniture.......", 1, 640.0),
            // A value already closed this row: the dots are dropped.
            line_at("Amount of subscribed capital....... 0,00", 1, 628.0),
            line_at("....", 1, 616.0),
            // Dots after a plain line, a dots-and-number table fragment, or
            // more dots belong to nothing.
            line_at("2 849,23", 1, 604.0),
            line_at(".....................", 1, 592.0),
            line_at("..........", 1, 580.0),
            line_at("............. 19.2", 1, 568.0),
            line_at("..........", 1, 556.0),
            // A sentence's period is not a leader, and a lone ellipsis is text.
            line_at("Introduction.", 1, 544.0),
            line_at("......", 1, 532.0),
            line_at("...", 1, 520.0),
            line_at("Closing line", 1, 508.0),
            // A run a paragraph-sized gap below a leader line is not its tail.
            line_at("Far leader........", 1, 496.0),
            line_at("......", 1, 296.0),
        ];
        let md = to_markdown_from_lines(lines, MarkdownOptions::default());
        // Runs after a leader line are folded; runs after anything else keep
        // their usual line of their own, as does a lone ellipsis.
        let orphan_runs = md
            .lines()
            .filter(|l| {
                let t = l.trim();
                t.len() >= 4 && t.chars().all(|c| c == '.')
            })
            .count();
        assert_eq!(orphan_runs, 6, "{md}");
        assert!(md.contains("Far leader........\n"), "{md}");
        assert!(
            !md.contains("Far leader........."),
            "no fold across a paragraph gap:\n{md}"
        );
        assert!(
            md.contains("\n... Closing line") && !md.contains("Introduction...."),
            "the ellipsis survives as text and is not folded into the sentence:\n{md}"
        );
        assert!(md.contains("Total assets.............."), "{md}");
        assert!(md.contains("as per list \"G\"............."), "{md}");
        assert!(md.contains("Deficiency......."), "{md}");
        assert!(md.contains("capital....... 0,00"), "{md}");
        assert!(
            !md.contains("0,00."),
            "a closed row takes no trailing dots:\n{md}"
        );
        assert!(md.contains("2 849,23"), "{md}");
        assert!(
            !md.contains("2 849,23."),
            "dots are not glued to a plain line:\n{md}"
        );
        assert!(md.contains("............. 19.2"), "{md}");
        assert!(
            !md.contains("19.2."),
            "a dots-and-number fragment takes none:\n{md}"
        );
        assert!(md.contains("Introduction."), "{md}");
        assert!(
            !md.contains("Introduction.."),
            "a period is not a leader:\n{md}"
        );
    }

    #[test]
    fn quoted_prose_guard_keeps_quote_and_heading_boundaries() {
        let first =
            "“Every member keeps a careful record of each decision and its supporting evidence";
        let last = "so that anyone can review the work and understand how the result was reached.”";
        for (left, right, size) in [
            ("“Collected Notes", "and Practical Examples”", 13.0),
            (first, last, 16.0),
            (first, "so that anyone can review the work and understand how the result was reached.", 13.0),
            (first, "so that anyone can review the work and understand how the result was reached.\"", 13.0),
            ("“Every Member Keeps a Careful Record of Each Decision and Its Supporting Evidence”", "“Readers Can Review the Work and Understand How the Final Result Was Reached”", 13.0),
        ] {
            let lines = quoted_prose_fixture(left, right, size, true);
            let (_, quoted) = find_wrapped_bold_paragraph_lines(&lines, 12.0, 20.0);
            assert!(quoted.is_empty(), "{left} / {right}");
        }

        let options = MarkdownOptions {
            base_font_size: Some(12.0),
            ..MarkdownOptions::default()
        };
        for lines in [
            quoted_prose_fixture("“Collected Notes", "and Practical Examples”", 13.0, false),
            quoted_prose_fixture(first, last, 16.0, true),
        ] {
            let md = to_markdown_from_lines_with_tables_and_images(
                lines,
                options.clone(),
                HashMap::default(),
                HashMap::default(),
                &HashSet::default(),
            );
            assert!(
                md.lines()
                    .any(|line| line.starts_with('#') && line.contains('“')),
                "{md}"
            );
        }
    }
}
