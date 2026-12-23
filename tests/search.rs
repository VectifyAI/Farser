//! Search text of the fixtures: every one is read, and the words of each
//! reference transcript (`tests/snapshots/*.md`, Markdown of the same PDF)
//! are found in its search text.

use farser::search::{detect_and_search_pages_mem, search_text_mem, SearchOptions};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn native() -> SearchOptions {
    SearchOptions {
        ocr: false,
        ..SearchOptions::default()
    }
}

/// Lower-cased runs of letters and digits, two characters or longer, with
/// HTML tags dropped and superscript and subscript digits read as digits.
fn words(text: &str) -> HashSet<String> {
    let mut plain = String::with_capacity(text.len());
    let mut in_tag = false;
    for c in text.chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if in_tag => {}
            '⁰' => plain.push('0'),
            '¹' => plain.push('1'),
            '²' => plain.push('2'),
            '³' => plain.push('3'),
            '⁴'..='⁹' => plain.push(char::from(b'4' + (c as u32 - '⁴' as u32) as u8)),
            '₀'..='₉' => plain.push(char::from(b'0' + (c as u32 - '₀' as u32) as u8)),
            _ => plain.push(c),
        }
    }
    plain
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() >= 2)
        .map(str::to_lowercase)
        .collect()
}

#[test]
fn every_fixture_is_read_or_refused_cleanly() {
    let mut read = 0;
    for entry in std::fs::read_dir(fixtures()).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|e| e != "pdf") {
            continue;
        }
        let bytes = std::fs::read(&path).unwrap();
        match detect_and_search_pages_mem(&bytes) {
            Ok((info, pages)) => {
                assert_eq!(pages.len() as u32, info.page_count, "{}", path.display());
                read += 1;
            }
            Err(err) => {
                let name = path.file_name().unwrap().to_string_lossy();
                assert!(name.starts_with("encrypted"), "{name}: {err}");
            }
        }
    }
    assert!(read >= 40, "only {read} fixtures read");
}

#[test]
fn encrypted_fixture_opens_with_its_password() {
    let bytes = std::fs::read(fixtures().join("encrypted-secret123.pdf")).unwrap();
    assert!(search_text_mem(&bytes, Some("wrong"), &native()).is_err());
    let pages = search_text_mem(&bytes, Some("secret123"), &native()).unwrap();
    assert!(pages.iter().any(|p| !p.text.trim().is_empty()));
}

#[test]
fn search_text_holds_the_words_of_each_reference_transcript() {
    let snapshots = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/snapshots");
    let (mut found, mut total) = (0usize, 0usize);
    for entry in std::fs::read_dir(&snapshots).unwrap() {
        let md = entry.unwrap().path();
        let pdf = fixtures()
            .join(md.file_stem().unwrap())
            .with_extension("pdf");
        if !pdf.exists() {
            continue;
        }
        let expected = words(&std::fs::read_to_string(&md).unwrap());
        let bytes = std::fs::read(&pdf).unwrap();
        let text: String = search_text_mem(&bytes, None, &native())
            .unwrap()
            .into_iter()
            .map(|p| p.text + "\n")
            .collect();
        let got = words(&text);
        let hit = expected.iter().filter(|w| got.contains(*w)).count();
        let recall = hit as f64 / expected.len().max(1) as f64;
        eprintln!(
            "{:.3} {}",
            recall,
            md.file_name().unwrap().to_string_lossy()
        );
        assert!(recall >= 0.9, "{}: recall {recall:.3}", md.display());
        found += hit;
        total += expected.len();
    }
    let recall = found as f64 / total as f64;
    eprintln!("overall {recall:.3} over {total} words");
    assert!(recall >= 0.97, "overall recall {recall:.3}");
}

#[test]
fn ocr_model_names() {
    use farser::search::OcrModel;
    assert_eq!("small".parse::<OcrModel>(), Ok(OcrModel::Small));
    assert_eq!("tiny".parse::<OcrModel>(), Ok(OcrModel::Tiny));
    assert!("medium".parse::<OcrModel>().is_err());
    assert_eq!(
        farser::search::SearchOptions::default().ocr_model,
        OcrModel::Small
    );
}
