//! The headings' places in the Markdown. The heading detection
//! ([`crate::outline`]) says which text is a heading; everything else is the
//! Markdown layout's. A heading is found in its page's Markdown by its letters
//! and digits alone, so that markup, spacing and punctuation are no obstacle,
//! and what the layout took for a heading and the detection did not becomes
//! plain text again, unless it is numbered like one ("Item 1A. Risk Factors").

use std::sync::LazyLock;

use regex::Regex;
use unicode_normalization::UnicodeNormalization;

use crate::document::{Heading, ParsedDocument, ParsedPage};
use crate::fast::{HashMap, HashSet};

macro_rules! pattern {
    ($name:ident, $pattern:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($pattern).expect("pattern"));
    };
}
// A footnote's opening words.
pattern!(
    NOTE,
    r"^(\d+\s+)?(Id\.|(?i:see)\s+(also|id\.|supra|infra|e\.g\.)|(?i:see),\s+e\.g\.)"
);
pattern!(
    NUMBERED,
    concat!(
        r"^((Item|Note|Exhibit|Section|Chapter|Article|Appendix|PART|Part)\s+[\dIVXA-Z]+[A-Z]?\b",
        r"|([A-Z]|[IVX]+|\d+(\.\d+)*)\.\s+[A-Z]|\d+(\.\d+)+\s+[A-Z])"
    )
);
pattern!(HEAD, r"^#{1,6}\s+");
pattern!(ARXIV_STAMP, r"^arXiv:");
pattern!(TAG, r"</?(sub|sup|u)>");

/// The longest text a numbered heading of the layout's own may have.
const MAX_NUMBERED_CHARS: usize = 120;

/// The document with the detection's headings as the Markdown's only ones:
/// `#` for the title, `##` for every other.
pub(crate) fn place(pages: Vec<ParsedPage>, found: crate::outline::Found) -> ParsedDocument {
    use rayon::prelude::*;
    let titles: Vec<(u32, String)> = without_repeats(found.headings)
        .into_iter()
        .filter(|(_, title)| !NOTE.is_match(title))
        .collect();
    let mut by_page: HashMap<u32, Vec<&str>> = HashMap::default();
    for (page, title) in &titles {
        by_page.entry(*page).or_default().push(title);
    }
    let on = |page: u32| by_page.get(&page).map_or(&[][..], Vec::as_slice);
    let title = pages
        .first()
        .and_then(|first| document_title(&first.markdown, found.title, on(first.page)));
    let first = pages.first().map(|page| page.page);
    let (pages, headings): (Vec<ParsedPage>, Vec<Vec<Heading>>) = pages
        .into_par_iter()
        .map(|mut page| {
            let title = title.as_deref().filter(|_| Some(page.page) == first);
            let (markdown, placed) = place_on_page(&page.markdown, on(page.page), title);
            page.markdown = markdown;
            let headings = placed
                .into_iter()
                .map(|title| Heading {
                    page: page.page,
                    title,
                })
                .collect();
            (page, headings)
        })
        .unzip();
    ParsedDocument {
        title,
        pages,
        headings: headings.into_iter().flatten().collect(),
    }
}

/// The detection's title if the first page's Markdown has it as a heading,
/// else that page's biggest heading before its first section.
fn document_title(markdown: &str, found: Option<String>, sections: &[&str]) -> Option<String> {
    let heads: Vec<(usize, String)> = markdown
        .lines()
        .filter_map(|line| {
            let mark = HEAD.find(line)?;
            Some((mark.as_str().trim().len(), plain(&line[mark.end()..])))
        })
        .collect();
    let same = |a: &str, b: &str| letters(a) == letters(b);
    found
        .filter(|title| heads.iter().any(|(_, head)| same(head, title)))
        .or_else(|| {
            heads
                .iter()
                .take_while(|(_, head)| !sections.iter().any(|section| same(section, head)))
                .filter(|(_, head)| !ARXIV_STAMP.is_match(head))
                .min_by_key(|(level, _)| *level)
                .map(|(_, head)| head.clone())
        })
}

/// A title on three pages in a row is a running title, and is listed once; so
/// is one a page has twice.
fn without_repeats(titles: Vec<(u32, String)>) -> Vec<(u32, String)> {
    let mut on: HashMap<String, HashSet<u32>> = HashMap::default();
    for (page, title) in &titles {
        on.entry(title.to_lowercase()).or_default().insert(*page);
    }
    let mut seen = HashSet::default();
    titles
        .into_iter()
        .filter(|(page, title)| {
            let title = title.to_lowercase();
            let pages = &on[&title];
            let running = pages
                .iter()
                .any(|first| pages.contains(&(first + 1)) && pages.contains(&(first + 2)));
            seen.insert((title, if running { 0 } else { *page }))
        })
        .collect()
}

/// `c` as it is compared: compatibility forms and case folded, and nothing
/// but letters and digits.
fn fold(c: char) -> impl Iterator<Item = char> {
    std::iter::once(c)
        .nfkc()
        .flat_map(char::to_lowercase)
        .filter(|c| c.is_alphanumeric())
}

fn letters(text: &str) -> Vec<char> {
    TAG.replace_all(text, "").chars().flat_map(fold).collect()
}

/// A heading's text without emphasis and tags.
fn plain(text: &str) -> String {
    let text = TAG.replace_all(text, "").replace('*', "");
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Bytes `start..end` of the page, on line `line`.
#[derive(Clone, Copy)]
struct Place {
    start: usize,
    end: usize,
    line: usize,
}

struct Line<'a> {
    text: &'a str,
    start: usize,
    /// The layout made it a heading.
    head: bool,
    /// Inside a code block.
    code: bool,
}

/// A heading's bytes in the page.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Span {
    start: usize,
    end: usize,
    is_title: bool,
}

/// A page's Markdown, and its letters and digits with the bytes each stands
/// at. A table or a fence is one NUL, which no heading matches.
struct PageText<'a> {
    markdown: &'a str,
    lines: Vec<Line<'a>>,
    letters: Vec<char>,
    places: Vec<Place>,
}

impl<'a> PageText<'a> {
    fn new(markdown: &'a str) -> Self {
        let mut page = PageText {
            markdown,
            lines: Vec::new(),
            letters: Vec::new(),
            places: Vec::new(),
        };
        let (mut start, mut code) = (0, false);
        for (line, text) in markdown.split('\n').enumerate() {
            let fence = text.starts_with("```");
            if fence || (!code && text.starts_with('|')) {
                page.letters.push('\0');
                page.places.push(Place {
                    start,
                    end: start,
                    line,
                });
            } else {
                page.add_letters(text, start, line);
            }
            page.lines.push(Line {
                text,
                start,
                head: !code && HEAD.is_match(text),
                code,
            });
            code ^= fence;
            start += text.len() + 1;
        }
        page
    }

    fn add_letters(&mut self, text: &str, start: usize, line: usize) {
        let tags: Vec<_> = TAG.find_iter(text).map(|tag| tag.range()).collect();
        for (i, c) in text.char_indices() {
            if tags.iter().any(|tag| tag.contains(&i)) {
                continue;
            }
            for letter in fold(c) {
                self.letters.push(letter);
                self.places.push(Place {
                    start: start + i,
                    end: start + i + c.len_utf8(),
                    line,
                });
            }
        }
    }

    fn starts_line(&self, i: usize) -> bool {
        i == 0 || self.places[i - 1].line != self.places[i].line
    }

    fn ends_line(&self, i: usize) -> bool {
        i + 1 == self.places.len() || self.places[i + 1].line != self.places[i].line
    }

    /// Whether a word may start at letter `i`.
    fn starts_word(&self, i: usize) -> bool {
        self.starts_line(i) || self.places[i - 1].end < self.places[i].start
    }

    /// Each heading's place. A heading goes where it fits best: a line that is
    /// a heading already, a line of its own, the start of a line, or, for a
    /// longer one, past a sentence's end.
    fn find(&self, title: Option<&str>, headings: &[&str]) -> Vec<Span> {
        let mut words: HashMap<char, Vec<usize>> = HashMap::default();
        for (i, &letter) in self.letters.iter().enumerate() {
            if self.starts_word(i) {
                words.entry(letter).or_default().push(i);
            }
        }
        let mut taken = vec![false; self.letters.len()];
        let mut spans = Vec::new();
        let wanted = title
            .iter()
            .map(|title| (*title, true))
            .chain(headings.iter().map(|heading| (*heading, false)));
        for (text, is_title) in wanted {
            let text = letters(text);
            let Some(starts) = text.first().and_then(|first| words.get(first)) else {
                continue;
            };
            let mut best: Option<(u8, usize)> = None;
            for &i in starts {
                let end = i + text.len();
                if self.letters.get(i..end) != Some(&text[..]) || taken[i..end].contains(&true) {
                    continue;
                }
                let fit = self.fit(i, end, is_title);
                if fit > best.map_or(0, |(fit, _)| fit) {
                    best = Some((fit, i));
                }
            }
            if let Some((_, i)) = best {
                let end = i + text.len();
                taken[i..end].fill(true);
                spans.push(Span {
                    start: self.places[i].start,
                    end: self.places[end - 1].end,
                    is_title,
                });
            }
        }
        spans.sort();
        spans
    }

    /// How well letters `i..end` stand as a heading; 0 is not at all.
    fn fit(&self, i: usize, end: usize, is_title: bool) -> u8 {
        let whole_line = self.ends_line(end - 1);
        if !whole_line && self.places[end - 1].end >= self.places[end].start {
            return 0; // ends inside a word
        }
        if self.starts_line(i) {
            return match () {
                () if self.lines[self.places[i].line].head => 4,
                () if whole_line => 3,
                () if end - i >= 4 => 2,
                () => 0,
            };
        }
        let before = self
            .markdown
            .get(self.places[i - 1].end..self.places[i].start)
            .unwrap_or("");
        u8::from(!is_title && end - i >= 8 && before.contains(['.', '!', '?', ':', '*', '”']))
    }

    /// Where the closing punctuation and markup after byte `from` ends.
    fn end_of_marks(&self, from: usize) -> usize {
        let rest = &self.markdown[from..];
        let line = &rest[..rest.find('\n').unwrap_or(rest.len())];
        let mut end = 0;
        while let Some(c) = line[end..].chars().next() {
            let tag = TAG
                .find(&line[end..])
                .filter(|tag| tag.start() == 0 && tag.as_str().starts_with("</"));
            if let Some(tag) = tag {
                end += tag.end();
            } else if c.is_whitespace() || c.is_alphanumeric() || c == '(' || c == '<' {
                break;
            } else {
                end += c.len_utf8();
            }
        }
        from + end
    }
}

fn open_bold(text: &str) -> bool {
    text.matches("**").count() % 2 == 1
}

/// A page's Markdown with `headings` (and `title`) in place, and the texts of
/// its headings in order, without the title.
fn place_on_page(markdown: &str, headings: &[&str], title: Option<&str>) -> (String, Vec<String>) {
    let mut out = String::with_capacity(markdown.len() + 64);
    let mut placed = Vec::new();
    if markdown.trim().is_empty() {
        for heading in headings {
            out.push_str(&format!("## {heading}\n\n"));
            placed.push(heading.to_string());
        }
        return (out, placed);
    }
    let page = PageText::new(markdown);
    let spans = page.find(title, headings);
    let contents = markdown.contains(". . . .") || markdown.contains(".....");
    let mut spans = spans.into_iter().peekable();
    let mut done = 0;
    for line in &page.lines {
        let end = line.start + line.text.len();
        if done > end {
            continue; // inside a heading that ran over lines
        }
        let mut from = done.max(line.start);
        let mut untouched = from == line.start;
        let mut reopen = false;
        while let Some(span) = spans.next_if(|span| (line.start..=end).contains(&span.start)) {
            let mut before = markdown[from..span.start].to_string();
            if untouched && line.head {
                before = HEAD.replace(&before, "").to_string();
            }
            if reopen {
                before.insert_str(0, "**");
            }
            let bold = open_bold(&before);
            if !letters(&before).is_empty() {
                out.push_str(before.trim_end());
                if bold {
                    out.push_str("**");
                }
                out.push_str("\n\n");
            }
            if line.code {
                out.push_str("```\n\n");
            }
            let lines: Vec<_> = markdown[span.start..span.end]
                .split('\n')
                .map(|line| HEAD.replace(line, ""))
                .collect();
            let text = plain(&lines.join(" "));
            from = page.end_of_marks(span.end);
            let marks = TAG
                .replace_all(&markdown[span.end..from], "")
                .replace('*', "");
            out.push_str(if span.is_title { "# " } else { "## " });
            out.push_str(&text);
            out.push_str(&marks);
            out.push_str("\n\n");
            if !span.is_title {
                placed.push(text);
            }
            if line.code {
                out.push_str("```\n");
            }
            reopen = bold ^ open_bold(&markdown[span.start..from]);
            untouched = false;
            done = from;
        }
        if from <= end {
            let rest = &markdown[from..end];
            if untouched && line.head {
                let text = HEAD.replace(rest, "");
                let heading = plain(&text);
                if !contents
                    && heading.chars().count() <= MAX_NUMBERED_CHARS
                    && NUMBERED.is_match(&heading)
                {
                    out.push_str("## ");
                    placed.push(heading);
                }
                out.push_str(&text);
            } else if untouched {
                out.push_str(rest);
            } else {
                let rest = rest.trim_start();
                let text = !letters(rest).is_empty();
                if reopen && text {
                    out.push_str("**");
                }
                if text || rest.starts_with("```") {
                    out.push_str(rest);
                }
            }
        }
        out.push('\n');
        done = done.max(end + 1);
    }
    while out.contains("\n\n\n") {
        out = out.replace("\n\n\n", "\n\n");
    }
    out.truncate(out.trim_end().len());
    out.push('\n');
    (out, placed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn placed(markdown: &str, headings: &[&str]) -> String {
        place_on_page(markdown, headings, None).0
    }

    #[test]
    fn a_line_becomes_a_heading_and_a_wrong_one_becomes_text() {
        let text = placed("# Big quote\n\n**Methods**\n\nWe did it.\n", &["Methods"]);
        assert_eq!(text, "Big quote\n\n## Methods\n\nWe did it.\n");
    }

    #[test]
    fn a_numbered_heading_of_the_layout_stays() {
        let text = placed("### Item 1A. Risk Factors\n\nRisks.\n", &[]);
        assert_eq!(text, "## Item 1A. Risk Factors\n\nRisks.\n");
    }

    #[test]
    fn a_run_in_heading_is_cut_from_its_paragraph() {
        let text = placed("**Data sets.** We use two.\n", &["Data sets"]);
        assert_eq!(text, "## Data sets.\n\nWe use two.\n");
    }

    #[test]
    fn a_heading_over_two_lines_is_one() {
        let text = placed(
            "## Results and\n## Discussion\n\nText.\n",
            &["Results and Discussion"],
        );
        assert_eq!(text, "## Results and Discussion\n\nText.\n");
    }

    #[test]
    fn a_word_inside_a_sentence_or_a_table_is_no_heading() {
        let markdown = "We show the results here.\n\n|Results|\n|---|\n";
        assert_eq!(placed(markdown, &["Results"]), markdown);
    }

    #[test]
    fn a_running_title_is_listed_once() {
        let title = |page| (page, "Annual Report".to_string());
        assert_eq!(
            without_repeats(vec![title(1), title(2), title(3)]),
            vec![title(1)]
        );
        assert_eq!(without_repeats(vec![title(1), title(3)]).len(), 2);
    }
}
