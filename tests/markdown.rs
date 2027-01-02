//! Markdown of the fixtures: every page is there, the headings listed are the
//! headings in the text, and the words of each reference transcript are found.

use farser::{parse_mem, ParseOptions, ParsedDocument, TextSource};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn parse(name: &str) -> ParsedDocument {
    let bytes = std::fs::read(fixtures().join(name)).unwrap();
    parse_mem(&bytes, None, &ParseOptions::default()).unwrap()
}

fn words(text: &str) -> HashSet<String> {
    text.replace("<sup>", "")
        .replace("</sup>", "")
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| word.chars().count() >= 2)
        .map(str::to_lowercase)
        .collect()
}

#[test]
fn headings_listed_are_the_headings_in_the_text() {
    let mut read = 0;
    for entry in std::fs::read_dir(fixtures()).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|e| e != "pdf") {
            continue;
        }
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if name.starts_with("encrypted") {
            continue;
        }
        let doc = parse(&name);
        for (index, page) in doc.pages.iter().enumerate() {
            assert_eq!(page.page as usize, index + 1, "{name}");
            let listed: Vec<&str> = doc
                .headings
                .iter()
                .filter(|heading| heading.page == page.page)
                .map(|heading| heading.title.as_str())
                .collect();
            let marked: Vec<&str> = page
                .markdown
                .lines()
                .filter_map(|line| line.strip_prefix("## "))
                .collect();
            assert_eq!(listed.len(), marked.len(), "{name} page {}", page.page);
            for (listed, marked) in listed.iter().zip(&marked) {
                assert!(
                    words(listed).is_subset(&words(marked)),
                    "{name} page {}: {listed:?} / {marked:?}",
                    page.page
                );
            }
        }
        read += 1;
    }
    assert!(read >= 40, "only {read} fixtures read");
}

#[test]
fn a_document_with_sections() {
    let doc = parse("firecrawl_docs_tagged.pdf");
    assert_eq!(doc.title.as_deref(), Some("Firecrawl API Documentation"));
    let titles: Vec<&str> = doc.headings.iter().map(|h| h.title.as_str()).collect();
    assert!(titles.contains(&"Quick Start") && titles.contains(&"Scrape Endpoint"));
    let markdown = doc.markdown();
    assert!(markdown.starts_with("# Firecrawl API Documentation\n"));
    assert!(markdown.contains("\n## Scrape Endpoint\n"));
    assert!(markdown.contains("|Parameter|Type|Default|Description|"));
}

#[test]
fn a_scan_says_it_needs_ocr() {
    let doc = parse("scan_with_native_header_text.pdf");
    assert!(doc.pages[0].needs_ocr && !doc.pages[0].ocr_reasons.is_empty());
    assert_eq!(doc.pages[0].source, TextSource::Native);
}

/// A page with a line of visible text over an image of the whole page, and
/// `hidden` lines of invisible text.
fn stamped_scan(hidden: usize) -> Vec<u8> {
    use lopdf::{dictionary, Document, Object, Stream};
    let mut content = String::from(
        "q 612 0 0 792 0 0 cm /Im1 Do Q\nBT /F1 9 Tf 0 Tr 72 30 Td (Downloaded by guest) Tj ET\n",
    );
    for line in 0..hidden {
        let y = 720 - 14 * line;
        content +=
            &format!("BT /F1 11 Tf 3 Tr 72 {y} Td (Sentence {line} of the article.) Tj ET\n");
    }
    let mut doc = Document::with_version("1.5");
    let pages = doc.new_object_id();
    let font = doc.add_object(dictionary! {
        "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica",
        "Encoding" => "WinAnsiEncoding",
    });
    let image = doc.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject", "Subtype" => "Image", "Width" => 1, "Height" => 1,
            "ColorSpace" => "DeviceGray", "BitsPerComponent" => 8,
        },
        vec![255],
    ));
    let content = doc.add_object(Stream::new(dictionary! {}, content.into_bytes()));
    let page = doc.add_object(dictionary! {
        "Type" => "Page", "Parent" => pages, "Contents" => content,
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        "Resources" => dictionary! {
            "Font" => dictionary! { "F1" => font },
            "XObject" => dictionary! { "Im1" => image },
        },
    });
    doc.objects.insert(
        pages,
        Object::Dictionary(dictionary! {
            "Type" => "Pages", "Kids" => vec![page.into()], "Count" => 1,
        }),
    );
    let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages });
    doc.trailer.set("Root", catalog);
    let mut bytes = Vec::new();
    doc.save_to(&mut bytes).unwrap();
    bytes
}

#[test]
fn a_scan_with_a_stamp_needs_ocr() {
    let read = |hidden| {
        let options = ParseOptions::default();
        parse_mem(&stamped_scan(hidden), None, &options)
            .unwrap()
            .pages
            .remove(0)
    };
    let scan = read(20);
    assert!(scan.needs_ocr);
    assert_eq!(scan.ocr_reasons, ["invisible_text_layer"]);
    // Its text is what the page shows as text, not the layer.
    assert!(scan.markdown.contains("Downloaded by guest"));
    assert!(!scan.markdown.contains("Sentence"));
    // An invisible line or two beside the visible text are no such layer.
    assert!(!read(2).needs_ocr);
}

#[cfg(not(feature = "ocr"))]
#[test]
fn ocr_without_the_feature_is_an_error() {
    let bytes = std::fs::read(fixtures().join("scan_with_native_header_text.pdf")).unwrap();
    let options = ParseOptions {
        ocr: true,
        ..ParseOptions::default()
    };
    assert!(parse_mem(&bytes, None, &options).is_err());
}

#[test]
fn encrypted_fixture_opens_with_its_password() {
    let bytes = std::fs::read(fixtures().join("encrypted-secret123.pdf")).unwrap();
    let options = ParseOptions::default();
    assert!(parse_mem(&bytes, Some("wrong"), &options).is_err());
    let doc = parse_mem(&bytes, Some("secret123"), &options).unwrap();
    assert!(!doc.markdown().trim().is_empty());
}

#[test]
fn markdown_holds_the_words_of_each_reference_transcript() {
    let snapshots = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/snapshots");
    for entry in std::fs::read_dir(&snapshots).unwrap() {
        let transcript = entry.unwrap().path();
        let name = transcript.file_stem().unwrap().to_string_lossy();
        if !fixtures().join(format!("{name}.pdf")).exists() {
            continue;
        }
        let expected = words(&std::fs::read_to_string(&transcript).unwrap());
        let got = words(&parse(&format!("{name}.pdf")).markdown());
        let hit = expected.iter().filter(|word| got.contains(*word)).count();
        let recall = hit as f64 / expected.len().max(1) as f64;
        eprintln!("{recall:.3} {name}");
        assert!(recall >= 0.9, "{name}: recall {recall:.3}");
    }
}
